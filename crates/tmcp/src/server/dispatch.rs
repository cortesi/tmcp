//! The dispatch of one request to a server handler, in both eras.
//!
//! A connection, an endpoint, and a host in the same process each own one
//! [`Shared`] state, build the context of each request on it, and pass the
//! request to [`dispatch`].

use std::{
    any::Any,
    collections::HashMap,
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
};

use futures::FutureExt;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use super::{
    RequestPrincipal, Server,
    held::{Event, HeldTable, OpenedState},
    rounds,
    scope::{Outlet, Scope},
    state::StateBinding,
    subscriptions::{self, ChangeQueue, SubscriptionHub},
};
use crate::{
    Error, Result, ServerCtx, ServerHandler,
    connection::describe,
    custom,
    era::{RequestContext, accepts_input_required},
    jsonrpc::{jsonrpc_response_in, params_object, parse_typed_request, result_object},
    legacy::session::{self, LegacySession, LegacyState},
    request_handler::{RequestHandler, request_body},
    schema::{legacy::project_legacy_result, *},
    tasks::missing_tasks_extension,
};

/// Where the server-wide notifications of a handler go.
pub enum Audience {
    /// To the host that drives the handler in its own process.
    Host(Outlet),
    /// To the client of a connection, and to its subscriptions.
    Connection(Outlet),
    /// To the subscriptions of an endpoint.
    Endpoint,
}

/// What `describe` says about each modern request.
#[derive(Default)]
struct Described {
    /// The server software, for the `_meta` of the results.
    server_info: Option<Implementation>,
    /// The capabilities of the server, unless it cannot describe itself.
    capabilities: Option<ServerCapabilities>,
}

/// Return whether `capabilities` advertise the feature that `method` belongs
/// to. A method outside the features needs none.
fn advertises(capabilities: &ServerCapabilities, method: &str) -> bool {
    match method {
        "tools/list" | "tools/call" => capabilities.tools.is_some(),
        "prompts/list" | "prompts/get" => capabilities.prompts.is_some(),
        "resources/list" | "resources/templates/list" | "resources/read" => {
            capabilities.resources.is_some()
        }
        "completion/complete" => capabilities.completions.is_some(),
        "tasks/get" | "tasks/update" | "tasks/cancel" => {
            capabilities.supports_extension(TASKS_EXTENSION)
        }
        _ => true,
    }
}

/// Refuse a request for a feature that the server does not advertise. The
/// capabilities can change, so only the current ones refuse it, not those that
/// are `known` from before.
async fn check_advertised<H: ServerHandler + ?Sized>(
    handler: &H,
    ctx: &ServerCtx,
    known: Option<&ServerCapabilities>,
    method: &str,
) -> Result<()> {
    if known.is_some_and(|known| advertises(known, method)) {
        return Ok(());
    }
    match describe(handler, ctx).await {
        Ok(current) if !advertises(&current.capabilities, method) => {
            debug!("Refused {method}: `describe` does not declare its capability");
            Err(Error::MethodNotFound(method.to_owned()))
        }
        _ => Ok(()),
    }
}

/// The state that the requests of one connection, endpoint, or host share.
pub struct Shared {
    /// The protocol versions of the server.
    pub versions: SupportedProtocolVersions,
    /// The cache hints of a list or discovery result that sets none.
    cache: CacheHints,
    /// Where the server-wide notifications go.
    audience: Audience,
    /// The description of the server, from the first modern request on.
    described: OnceCell<Described>,
    /// The handlers that wait for the retry of a request that asked for
    /// client input.
    pub held: Arc<HeldTable>,
    /// The open subscriptions of modern clients.
    pub hub: SubscriptionHub,
    /// The state of a legacy client.
    pub legacy: LegacyState,
    /// The followed resource URIs that the handler knows of. The lock orders
    /// the changes and the calls that report them.
    pub reported: AsyncMutex<Vec<String>>,
    /// The header parameters of each tool that a modern HTTP call has looked
    /// up. A change of the tool list clears it.
    pub header_params: Mutex<HashMap<String, Arc<[HeaderParam]>>>,
    /// Cancelled when no more input can come from the client, or the server
    /// stops.
    pub closed: CancellationToken,
}

impl Shared {
    /// Create the state of a connection or an endpoint of `server`.
    pub fn new(server: &Server, audience: Audience) -> Arc<Self> {
        Arc::new(Self {
            versions: server.protocol_versions.clone(),
            cache: server.cache,
            audience,
            described: OnceCell::new(),
            held: Arc::new(HeldTable::new(server.state_key)),
            hub: SubscriptionHub::default(),
            legacy: LegacyState::default(),
            reported: AsyncMutex::default(),
            header_params: Mutex::default(),
            closed: CancellationToken::new(),
        })
    }

    /// Create the state of a host whose notifications go to `outlet`.
    pub fn host(outlet: Outlet) -> Arc<Self> {
        Arc::new(Self {
            versions: SupportedProtocolVersions::default(),
            cache: CacheHints::default(),
            audience: Audience::Host(outlet),
            described: OnceCell::new(),
            held: Arc::new(HeldTable::new(None)),
            hub: SubscriptionHub::default(),
            legacy: LegacyState::default(),
            reported: AsyncMutex::default(),
            header_params: Mutex::default(),
            closed: CancellationToken::new(),
        })
    }

    /// Return whether a host in the same process drives the handler.
    pub fn is_host(&self) -> bool {
        matches!(self.audience, Audience::Host(_))
    }

    /// Return the era of the client outside a request.
    pub fn era(&self) -> Era {
        match self.audience {
            Audience::Host(_) => Era::Legacy,
            Audience::Endpoint => Era::Modern,
            Audience::Connection(_)
                if self.legacy.session.get().is_some()
                    || !self.versions.supports_era(Era::Modern) =>
            {
                Era::Legacy
            }
            Audience::Connection(_) => Era::Modern,
        }
    }

    /// Send a notification that concerns the whole server: to the
    /// subscriptions that asked for it, and to a legacy client that admits
    /// it.
    pub fn announce(&self, notification: &ServerNotification) -> Result<()> {
        if matches!(notification, ServerNotification::ToolListChanged { .. }) {
            self.header_params
                .lock()
                .expect("the header parameter cache is not poisoned")
                .clear();
        }
        self.hub.publish(notification);
        self.notify_legacy(notification)
    }

    /// Send a notification that concerns the whole server, and log a failure.
    pub fn broadcast(&self, notification: &ServerNotification) {
        if let Err(error) = self.announce(notification) {
            error!("Failed to send server notification: {error}");
        }
    }

    /// Send a notification to a host, or to a legacy client that admits it.
    pub fn notify_legacy(&self, notification: &ServerNotification) -> Result<()> {
        match &self.audience {
            Audience::Host(outlet) => outlet.try_send(notification.clone()),
            Audience::Connection(outlet) if self.legacy.admits(notification) => {
                match outlet.try_send(notification.clone()) {
                    // The queue is full. A change must not get lost in it.
                    Err(Error::Transport(_)) if ChangeQueue::takes(notification) => {
                        self.legacy.defer(notification.clone());
                        Ok(())
                    }
                    sent => sent,
                }
            }
            Audience::Connection(_) | Audience::Endpoint => Ok(()),
        }
    }

    /// Return whether the client receives a log message of `level` for the
    /// request of `scope`.
    pub fn admits_log(&self, scope: &Scope, notification: &ServerNotification) -> bool {
        let ServerNotification::LoggingMessage { level, .. } = notification else {
            return true;
        };
        match &scope.request {
            Some(request) if request.era() == Era::Modern => {
                request.log_level.is_some_and(|minimum| *level >= minimum)
            }
            _ => self.is_host() || self.legacy.admits(notification),
        }
    }

    /// Tell the handler which resources the client follows, when they differ
    /// from the ones in `reported`, which the lock of [`Self::reported`]
    /// guards.
    pub async fn report_resources<H: ServerHandler + ?Sized>(
        &self,
        reported: &mut Vec<String>,
        handler: &H,
        ctx: &ServerCtx,
    ) -> Result<()> {
        let mut uris = self.hub.resource_uris();
        uris.extend(self.legacy.followed());
        uris.sort();
        uris.dedup();
        if uris != *reported {
            handler.resource_subscriptions_changed(ctx, &uris).await?;
            *reported = uris;
        }
        Ok(())
    }

    /// Return the description of the server, from `describe` on the first
    /// call that succeeds.
    async fn described<H: ServerHandler + ?Sized>(
        &self,
        handler: &H,
        ctx: &ServerCtx,
    ) -> &Described {
        /// The description of a server that cannot describe itself.
        static UNKNOWN: Described = Described {
            server_info: None,
            capabilities: None,
        };
        self.described
            .get_or_try_init(|| async {
                let description = describe(handler, ctx).await?;
                Ok::<_, Error>(Described {
                    capabilities: Some(description.capabilities),
                    server_info: description.server_info,
                })
            })
            .await
            .unwrap_or(&UNKNOWN)
    }
}

/// Run a callback or a request of a handler, and turn a panic into an error.
pub async fn caught<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            let message = panic_message(panic.as_ref());
            error!("The server handler panicked: {message}");
            Err(Error::InternalError(
                "the server handler panicked".to_owned(),
            ))
        })
}

/// Return the message of a panic.
fn panic_message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

/// Dispatch one request to `handler`, and return its result in the wire form
/// of the era of `ctx`.
///
/// `owner` owns the handler on a connection or an endpoint. It lets a handler
/// that asks for client input outlive a modern request.
pub async fn dispatch<H: ServerHandler + ?Sized>(
    handler: &H,
    owner: Option<&Arc<dyn ServerHandler>>,
    ctx: &ServerCtx,
    request: Request,
) -> Result<Map<String, Value>> {
    let Request { method, params } = request;
    debug!("Dispatching {method}");
    let shared = &ctx.shared;
    let era = ctx.era();
    let mut ctx = ctx.for_dispatch(params.as_ref().and_then(|params| params._meta.as_ref()));
    let _closing = ctx.scope.close_on_drop();
    // A host adds the server software itself, and receives every log message.
    let server_info = if era == Era::Modern && !shared.is_host() {
        let described = shared.described(handler, &ctx).await;
        let capabilities = described.capabilities.as_ref();
        if !capabilities.is_some_and(|known| known.logging.is_some()) {
            ctx.without_logs();
        }
        check_advertised(handler, &ctx, capabilities, &method).await?;
        described.server_info.as_ref()
    } else {
        None
    };
    let ctx = &ctx;

    // Params whose `_meta` does not encode have no object.
    let object = params.clone().and_then(|params| params_object(params).ok());
    let result = match parse_typed_request::<ClientRequest>(&method, params) {
        Ok(request) if accepts_input_required(&method) => {
            let round = with_input(handler, owner, ctx, &method, object.as_ref(), request);
            round
                .await
                .and_then(|value| refuse_unwanted_task(ctx, value))
        }
        Ok(request) => framework_request(handler, ctx, request).await,
        Err(Error::MethodNotFound(_)) if !custom::is_client_request_method(&method) => {
            custom_request(handler, ctx, &method, object).await
        }
        Err(error) => Err(error),
    };
    let mut result = match result {
        // Only an ask of a method that accepts one leaves as a result.
        Err(Error::InputRequired(_)) if !shared.is_host() || !accepts_input_required(&method) => {
            return Err(Error::InputNotAllowed { method });
        }
        result => result_object(result?)?,
    };
    match era {
        Era::Modern => project_modern_result(&method, &mut result, server_info, shared.cache),
        Era::Legacy => project_legacy_result(&method, &mut result),
    }
    Ok(result)
}

/// Answer a request that the framework serves itself, or pass it to the
/// handler.
async fn framework_request<H: ServerHandler + ?Sized>(
    handler: &H,
    ctx: &ServerCtx,
    request: ClientRequest,
) -> Result<Value> {
    let shared = &ctx.shared;
    match request {
        ClientRequest::Discover { .. } => discover(handler, ctx).await,
        ClientRequest::SubscriptionsListen { notifications, .. } => {
            subscriptions::listen(handler, ctx, shared, &notifications).await
        }
        // A connection starts its session itself.
        ClientRequest::Initialize {
            protocol_version,
            capabilities,
            client_info,
            ..
        } => {
            let versions = &shared.versions;
            let mut session =
                LegacySession::negotiate(versions, &protocol_version, *capabilities, client_info)?;
            let ctx = ctx.with_request_context(session.request_context());
            Ok(serde_json::to_value(
                session.describe(handler, &ctx).await?,
            )?)
        }
        ClientRequest::Subscribe { uri, .. } => {
            session::follow(handler, ctx, shared, uri, true).await?;
            Ok(Value::Object(Map::new()))
        }
        ClientRequest::Unsubscribe { uri, .. } => {
            session::follow(handler, ctx, shared, uri, false).await?;
            Ok(Value::Object(Map::new()))
        }
        request => {
            match &request {
                ClientRequest::GetTask { .. }
                | ClientRequest::UpdateTask { .. }
                | ClientRequest::CancelTask { .. } => require_tasks_extension(ctx)?,
                ClientRequest::SetLevel { level, .. } => {
                    if let Some(session) = shared.legacy.session.get() {
                        session.set_log_level(*level);
                    }
                }
                _ => {}
            }
            handler.handle_request(ctx, request).await
        }
    }
}

/// Run a request whose handler may ask for client input.
async fn with_input<H: ServerHandler + ?Sized>(
    handler: &H,
    owner: Option<&Arc<dyn ServerHandler>>,
    ctx: &ServerCtx,
    method: &str,
    params: Option<&Map<String, Value>>,
    request: ClientRequest,
) -> Result<Value> {
    if ctx.can_ask_directly() {
        return rounds::run(handler, ctx, request).await;
    }
    let (responses, state) = request.input();
    let responses = responses.cloned().unwrap_or_default();
    let state = state.map(str::to_owned);
    let Some(owner) = owner else {
        // The host answers an input-required result, and passes its state
        // back as it is.
        let ctx = ctx.with_input(responses, state);
        return handler.handle_request(&ctx, request).await;
    };
    let table = &ctx.shared.held;
    let principal = ctx.extensions().get::<RequestPrincipal>().cloned();
    let binding = StateBinding::new(method, params, principal);
    let start = |state| {
        let ctx = ctx.with_input(responses.clone(), state);
        let handler = Arc::clone(owner);
        table.start(ctx.scope.clone(), binding.clone(), |held| {
            let ctx = ctx.with_held(held);
            async move { handler.handle_request(&ctx, request).await }
        })
    };
    let round = match state
        .map(|state| table.open(&binding, &state))
        .transpose()?
    {
        Some(OpenedState::Held { handle, round }) => table.resume(
            (handle, round),
            &responses,
            ctx.scope.clone(),
            binding.clone(),
        )?,
        Some(OpenedState::Explicit(text)) => start(Some(text)),
        None => start(None),
    };
    let input = match round.next_event().await {
        Event::Outcome(outcome) => {
            round.finish();
            let mut input = match outcome {
                Err(Error::InputRequired(input)) => *input,
                outcome => return outcome,
            };
            check_leaving_input(ctx, &input)?;
            input.request_state = input.request_state.map(|text| table.seal(&binding, &text));
            input
        }
        Event::Asks(requests) => {
            let mut input = InputRequiredResult::new();
            input.input_requests = requests;
            check_leaving_input(ctx, &input)?;
            input.request_state = Some(round.park()?);
            input
        }
    };
    Ok(serde_json::to_value(input)?)
}

/// Check an input-required result that answers the request of `ctx`.
fn check_leaving_input(ctx: &ServerCtx, input: &InputRequiredResult) -> Result<()> {
    if ctx.is_cancelled() {
        return Err(ctx.cancelled_error());
    }
    check_input_requests(input)?;
    ctx.require_client_capability(&input.required_capabilities())
}

/// Check that an input-required result asks for something, or has a state. A
/// result with only a state asks the client to try again after a pause.
///
/// # Errors
///
/// Returns an internal error for an empty result: no retry could bring the
/// handler further.
pub fn check_input_requests(input: &InputRequiredResult) -> Result<()> {
    if input.input_requests.is_empty() && input.request_state.is_none() {
        return Err(Error::InternalError(
            "an input-required result has no input request and no state".to_owned(),
        ));
    }
    Ok(())
}

/// Answer a `server/discover` request from [`ServerHandler::describe`].
async fn discover<H: ServerHandler + ?Sized>(handler: &H, ctx: &ServerCtx) -> Result<Value> {
    let mut description = describe(handler, ctx).await?;
    let server_info = description.server_info.take();
    let mut result = DiscoverResult::new(description, &ctx.shared.versions);
    if let Some(server_info) = server_info {
        result = result.with_meta_entry(META_SERVER_INFO, serde_json::to_value(server_info)?);
    }
    Ok(serde_json::to_value(result)?)
}

/// Check that the client of the current request declared the Tasks
/// extension.
pub fn require_tasks_extension(ctx: &ServerCtx) -> Result<()> {
    if ctx.client_supports_extension(TASKS_EXTENSION) {
        Ok(())
    } else {
        Err(missing_tasks_extension())
    }
}

/// Refuse a task handle for a request that cannot receive one: a legacy
/// request, or a modern one whose client did not declare the Tasks
/// extension. A server must never send a task to such a client.
fn refuse_unwanted_task(ctx: &ServerCtx, result: Value) -> Result<Value> {
    if matches!(ResultType::of(&result), Ok(ResultType::Task)) && !ctx.accepts_tasks() {
        return Err(missing_tasks_extension());
    }
    Ok(result)
}

/// Answer a request with a method outside the MCP schema with
/// [`ServerHandler::custom_request`], within the payload limit of the handler.
async fn custom_request<H: ServerHandler + ?Sized>(
    handler: &H,
    ctx: &ServerCtx,
    method: &str,
    params: Option<Map<String, Value>>,
) -> Result<Value> {
    if let Some(params) = &params {
        custom::check_payload(method, params, handler.custom_request_limit())?;
    }
    handler
        .custom_request(ctx, method, params.map(Value::Object))
        .await
}

/// Return the request ID of the context of a host.
fn host_request_id(ctx: &ServerCtx) -> Result<RequestId> {
    ctx.request_id().cloned().ok_or_else(|| {
        Error::InvalidRequest(
            "a request context needs a request ID: use ServerCtx::for_request".to_owned(),
        )
    })
}

/// Handle one custom request with a server handler, without a transport.
///
/// The request takes the path of a custom request on a connection: tmcp
/// checks the payload limit of the handler and calls
/// [`ServerHandler::custom_request`], with a context that carries the progress
/// token and the other `_meta` fields of `params`. `context` is the context of
/// this request, as for [`handle_request`]; a context with a modern request
/// context serves a modern request.
///
/// # Errors
///
/// Returns [`Error::InvalidRequest`] when `context` has no request ID, and the
/// error of the handler, or [`Error::Cancelled`] when the token of `context`
/// is cancelled.
pub async fn handle_custom_request<H>(
    handler: &H,
    context: &ServerCtx,
    method: &str,
    params: Option<Map<String, Value>>,
) -> Result<Value>
where
    H: ServerHandler + ?Sized,
{
    host_request_id(context)?;
    let meta = params
        .as_ref()
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| serde_json::from_value(meta.clone()).ok());
    let ctx = context.for_dispatch(meta.as_ref());
    let _closing = ctx.scope.close_on_drop();
    let result = custom_request(handler, &ctx, method, params).await;
    if ctx.is_cancelled() {
        return Err(ctx.cancelled_error());
    }
    result
}

/// Handle one client request with a server handler, without a transport.
///
/// The request takes the path of a request on a connection: tmcp calls
/// [`ServerHandler::handle_request`], so an override of it (middleware) and
/// the conversion of invalid tool parameters into a tool error apply. The
/// result and the error are those that a [`Client`](crate::Client) across a
/// transport returns, and the result decodes into `T`.
///
/// `context` is the context of this request: derive it with
/// [`ServerCtx::for_request`] from a connection context, such as
/// [`ServerCtx::in_process`]. A request whose `_meta` names a modern protocol
/// version is served as a modern request; a context with a request context
/// (see [`ServerCtx::with_request_context`]) serves its era; any other request
/// is legacy. An initialize request negotiates a legacy version as a
/// connection does, and `server/discover` answers from
/// [`ServerHandler::describe`]. The host calls [`ServerHandler::on_connect`],
/// [`ServerHandler::notification`], and [`ServerHandler::on_shutdown`] itself.
///
/// A handler that asks for client input asks the client handler of
/// [`ServerCtx::in_process`] in both eras.
///
/// The handler runs in the task of the caller. When the token of `context` is
/// cancelled, the handler sees the cancellation, and this function returns
/// [`Error::Cancelled`] after the handler finishes, because a connection
/// sends no response for a cancelled request.
///
/// # Errors
///
/// Returns [`Error::InvalidRequest`] when `context` has no request ID.
pub async fn handle_request<H, T>(
    handler: &H,
    context: &ServerCtx,
    request: ClientRequest,
) -> Result<T>
where
    H: ServerHandler + ?Sized,
    T: DeserializeOwned,
{
    let request_id = host_request_id(context)?;
    let method = request.method();
    let context = match request.meta().and_then(RequestContext::from_meta) {
        Some(request_context) => context.with_request_context(request_context?),
        None => context.clone(),
    };
    let result = dispatch(handler, None, &context, request_body(&request)?).await;
    if context.is_cancelled() {
        return Err(context.cancelled_error());
    }
    let result = match result {
        Err(Error::InputRequired(input)) => return Err(Error::InputRequired(input)),
        result => result,
    };
    RequestHandler::decode_response(
        method,
        context.accepts_tasks(),
        jsonrpc_response_in(context.era(), request_id, result),
    )
}
