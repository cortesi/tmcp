use std::{
    collections::{HashMap, hash_map::Entry},
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use http::Extensions;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use tokio::{
    sync::mpsc::{self, error::TrySendError},
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    Error, Result,
    connection::ClientHandler,
    custom::{CustomRequest, check_payload},
    era::RequestContext,
    legacy::{LegacyCtx, client::handle_server_request, stream::RequestStream},
    request_handler::{
        DEFAULT_TIMEOUT_MS, NO_TIMEOUT_MS, RequestHandler, request_body, timeout_millis,
    },
    schema::{self},
    server::{
        dispatch::Shared,
        held::Held,
        scope::{Outlet, Scope},
    },
};

/// Requests in flight on one connection, each with the token that cancels it.
#[derive(Clone, Default)]
pub struct InFlight(Arc<Mutex<HashMap<schema::RequestId, CancellationToken>>>);

impl InFlight {
    /// Record that a request has started, and return its cancellation token,
    /// or `None` when a request with the same ID is in flight.
    pub fn begin(&self, request_id: &schema::RequestId) -> Option<CancellationToken> {
        match self
            .0
            .lock()
            .expect("in-flight request lock")
            .entry(request_id.clone())
        {
            Entry::Vacant(slot) => Some(slot.insert(CancellationToken::new()).clone()),
            Entry::Occupied(_) => None,
        }
    }

    /// Register a request with its cancellation token.
    fn track(&self, request_id: &schema::RequestId, token: CancellationToken) -> CancellationToken {
        self.0
            .lock()
            .expect("in-flight request lock")
            .insert(request_id.clone(), token.clone());
        token
    }

    /// Record that a request has finished, and return whether it was
    /// cancelled.
    ///
    /// The check and the removal are one step under the lock, and
    /// [`Self::cancel`] cancels under the same lock. Thus a cancellation
    /// either comes first and suppresses the response, or comes after and is
    /// ignored.
    pub fn finish(&self, request_id: &schema::RequestId) -> bool {
        self.0
            .lock()
            .expect("in-flight request lock")
            .remove(request_id)
            .is_some_and(|token| token.is_cancelled())
    }

    /// Cancel one in-flight request.
    ///
    /// Cancellations for requests that are not in flight (already completed,
    /// or never seen) are ignored, so late cancellations cannot grow state
    /// without bound.
    pub fn cancel(&self, request_id: &schema::RequestId) {
        let in_flight = self.0.lock().expect("in-flight request lock");
        if let Some(token) = in_flight.get(request_id) {
            token.cancel();
        }
    }
}

/// The context of a [`ClientHandler`] call: the server request that the call
/// answers, and a way to notify the server.
///
/// A clone may outlive the call. It stops working once its connection closes.
#[derive(Clone)]
pub struct ClientCtx {
    /// Sender for client notifications.
    pub(crate) notification_tx: mpsc::Sender<schema::ClientNotification>,
    /// The current request ID, if this context is handling a request.
    pub(crate) request_id: Option<schema::RequestId>,
    /// Cancellation of the server request that this context handles.
    cancel: Option<CancellationToken>,
    /// Server requests in flight on this connection.
    in_flight: InFlight,
}

impl ClientCtx {
    /// Create a new `ClientCtx` with the given notification sender.
    pub(crate) fn new(notification_tx: mpsc::Sender<schema::ClientNotification>) -> Self {
        Self {
            notification_tx,
            request_id: None,
            cancel: None,
            in_flight: InFlight::default(),
        }
    }

    /// Send a notification to the server.
    pub fn notify(&self, notification: schema::ClientNotification) -> Result<()> {
        self.notification_tx
            .try_send(notification)
            .map_err(|err| notification_send_error(&err))?;
        Ok(())
    }

    /// Return the ID of the server request that this context handles.
    #[must_use]
    pub fn request_id(&self) -> Option<&schema::RequestId> {
        self.request_id.as_ref()
    }

    /// Return whether the request that this context handles was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    /// Wait for cancellation of the request that this context handles.
    ///
    /// A request across a transport is cancelled when the server sends
    /// `notifications/cancelled` or the connection closes. The client sends
    /// no response to a cancelled request. A server in the same process (see
    /// [`ServerCtx::in_process`]) cancels a request when it stops waiting for
    /// the response. A context without a request never resolves this future.
    pub async fn cancelled(&self) {
        match &self.cancel {
            Some(token) => token.cancelled().await,
            None => pending().await,
        }
    }

    /// Create the context of one server request with its cancellation token.
    pub(crate) fn for_request(
        &self,
        request_id: schema::RequestId,
        cancel: CancellationToken,
    ) -> Self {
        let mut ctx = self.clone();
        ctx.request_id = Some(request_id);
        ctx.cancel = Some(cancel);
        ctx
    }

    /// Track a request until the server cancels it or the connection closes.
    pub(crate) fn begin_request(
        &self,
        request_id: &schema::RequestId,
        connection_closed: &CancellationToken,
    ) -> Self {
        let cancel = self
            .in_flight
            .track(request_id, connection_closed.child_token());
        self.for_request(request_id.clone(), cancel)
    }

    /// Stop tracking the request of this context, and return whether the
    /// server cancelled it. A cancelled request gets no response.
    pub(crate) fn finish_request(&self) -> bool {
        self.request_id
            .as_ref()
            .is_some_and(|request_id| self.in_flight.finish(request_id))
    }

    /// Cancel one server request that is in flight on this connection.
    pub(crate) fn mark_cancelled(&self, request_id: &schema::RequestId) {
        self.in_flight.cancel(request_id);
    }
}

/// Context provided to `ServerHandler` implementations for interacting with
/// clients
///
/// The framework derives a request-scoped clone for each handler invocation;
/// the underlying channels live for the duration of the connection. Handlers
/// may clone the context into spawned tasks (for example to emit progress),
/// but it stops working once its connection closes.
#[derive(Clone)]
pub struct ServerCtx {
    /// The state of the connection, the endpoint, or the host.
    pub(crate) shared: Arc<Shared>,
    /// The client that receives the requests of this server.
    peer: ClientPeer,
    /// The current request ID, if this context is handling a request.
    request_id: Option<schema::RequestId>,
    /// Per-request transport extensions.
    extensions: Extensions,
    /// Metadata fields the client sent with the active request, other than the
    /// progress token.
    request_meta: Option<Arc<Map<String, Value>>>,
    /// The protocol context, the cancellation, and the messages of the
    /// current request.
    pub(crate) scope: Scope,
    /// The held handler of a modern request that may ask for client input. It
    /// moves from one request to the next, so its scope replaces `scope`.
    held: Option<Arc<Held>>,
    /// What a retry of the current request carries for an explicit
    /// input-required result.
    input: Option<Arc<Input>>,
}

/// What a retry carries for a handler that asked with an explicit
/// input-required result.
struct Input {
    /// The answers.
    responses: schema::InputResponses,
    /// The state, as JSON text.
    state: Option<String>,
}

/// The client that receives the requests of a server.
#[derive(Clone)]
pub enum ClientPeer {
    /// A client across a transport. A notification-only context has no
    /// transport.
    Remote {
        /// The requests of the server to the client.
        requests: RequestHandler,
    },
    /// A client handler in the same process as the server.
    InProcess(Arc<InProcessClient>),
}

/// A client handler that a host runs in the same process as a server.
pub struct InProcessClient {
    /// The handler that answers each server request.
    handler: Arc<dyn ClientHandler>,
    /// The connection context of the handler. It cannot notify the server.
    context: ClientCtx,
    /// Next request ID counter.
    next_request_id: AtomicU64,
}

impl ClientPeer {
    /// Return the peer of a context that cannot send requests.
    pub(crate) fn absent() -> Self {
        Self::Remote {
            requests: RequestHandler::new(None, "srv-req".to_string()),
        }
    }
}

impl InProcessClient {
    /// Handle one request on its own task, and return its response.
    ///
    /// The handler runs until it finishes. When the caller stops waiting,
    /// because it drops the future or reaches the deadline, the context of the
    /// handler sees cancellation.
    async fn dispatch(
        &self,
        request: schema::Request,
        timeout_override: Option<Duration>,
    ) -> Result<schema::JSONRPCResponse> {
        let next = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request_id = schema::RequestId::String(format!("srv-req-{next}"));
        let cancel = CancellationToken::new();
        let context = self.context.for_request(request_id.clone(), cancel.clone());
        let handler = Arc::clone(&self.handler);
        let request = schema::JSONRPCRequest {
            jsonrpc: schema::JSONRPC_VERSION.to_string(),
            id: request_id.clone(),
            request,
        };
        let task = tokio::spawn(async move {
            handle_server_request(handler.as_ref(), &context, request).await
        });
        let guard = cancel.drop_guard();
        let timeout_ms = timeout_override.map_or(DEFAULT_TIMEOUT_MS, timeout_millis);
        let joined = if timeout_ms == NO_TIMEOUT_MS {
            task.await
        } else if let Ok(joined) = timeout(Duration::from_millis(timeout_ms), task).await {
            joined
        } else {
            debug!("In-process request {request_id} timed out after {timeout_ms}ms");
            return Err(Error::Timeout {
                request_id: Some(request_id.to_string()),
                timeout_ms,
            });
        };
        guard.disarm();
        joined.map_err(|error| Error::InternalError(format!("client handler failed: {error}")))
    }
}

impl ServerCtx {
    /// Create a context that can emit notifications but cannot request client
    /// actions.
    pub fn notification_only(notification_tx: mpsc::Sender<schema::ServerNotification>) -> Self {
        Self::hosted(notification_tx, ClientPeer::absent())
    }

    /// Create the connection context of a server that a host drives in its
    /// own process, without a transport.
    ///
    /// Server notifications go to `notification_tx`. Each request of the
    /// server to its client, standard or custom, goes to `client` on its own
    /// task. The requests keep their deadlines, cancellation, and payload
    /// limits, and the server sees the results and errors that a client across
    /// a transport gives. The [`ClientCtx`] of `client` cannot notify the
    /// server.
    ///
    /// Derive the context of each request with [`Self::for_request`], and
    /// dispatch the request with [`handle_request`](crate::handle_request).
    pub fn in_process(
        notification_tx: mpsc::Sender<schema::ServerNotification>,
        client: impl ClientHandler + 'static,
    ) -> Self {
        // The receiver is dropped, so a notification from the client handler
        // fails with a disconnected transport.
        let (client_notification_tx, _) = mpsc::channel(1);
        let client = InProcessClient {
            handler: Arc::new(client),
            context: ClientCtx::new(client_notification_tx),
            next_request_id: AtomicU64::new(1),
        };
        Self::hosted(notification_tx, ClientPeer::InProcess(Arc::new(client)))
    }

    /// Create the context of a host whose notifications go to
    /// `notification_tx`.
    fn hosted(notification_tx: mpsc::Sender<schema::ServerNotification>, peer: ClientPeer) -> Self {
        let outlet = Outlet::Channel(notification_tx);
        Self::new(Shared::host(outlet.clone()), peer, outlet)
    }

    /// Create a context for the client `peer`. The progress and the log
    /// messages of its requests go to `outlet`.
    pub(crate) fn new(shared: Arc<Shared>, peer: ClientPeer, outlet: Outlet) -> Self {
        Self {
            shared,
            peer,
            request_id: None,
            extensions: Extensions::new(),
            request_meta: None,
            scope: Scope::new(outlet),
            held: None,
            input: None,
        }
    }

    /// Return the scope of the request that the handler answers now. A held
    /// handler has none while it waits for a retry.
    fn current_scope(&self) -> Option<Scope> {
        match &self.held {
            Some(held) => held.current(),
            None => Some(self.scope.clone()),
        }
    }

    /// Send a notification to the client.
    ///
    /// Progress and log messages belong to the current request. They stop when
    /// the request is answered or cancelled, and a log message goes out only
    /// when the server declares the `logging` capability and the client asked
    /// for its level: with the log level of a modern request, or with
    /// `logging/setLevel` in the legacy era, where no level admits every
    /// message. [`LegacyCtx::notify`] sends them to a legacy client outside a
    /// request.
    ///
    /// Progress carries the token of the current request, from
    /// [`Self::progress_token`], and a higher value each time. A relay passes
    /// the values of its own server on in this way;
    /// [`Self::send_progress`] counts by itself.
    ///
    /// Any other notification, such as a list change or a task status,
    /// concerns the whole server. It reaches the modern subscriptions that ask
    /// for it, and a legacy client, even from a context that outlives its
    /// request.
    ///
    /// # Errors
    ///
    /// Returns an error when the notification queue is full or closed, and
    /// [`Error::InvalidRequest`] for progress with another token or a value
    /// that does not rise. A notification that the client does not receive is
    /// not an error.
    pub fn notify(&self, notification: schema::ServerNotification) -> Result<()> {
        if !matches!(
            notification,
            schema::ServerNotification::Progress { .. }
                | schema::ServerNotification::LoggingMessage { .. }
        ) {
            return self.shared.announce(&notification);
        }
        match self.current_scope() {
            Some(scope) if self.shared.admits_log(&scope, &notification) => {
                scope.send(notification)
            }
            _ => Ok(()),
        }
    }

    /// Return the ID of the current request.
    #[must_use]
    pub fn request_id(&self) -> Option<&schema::RequestId> {
        self.request_id.as_ref()
    }

    /// Create the context of one request: its ID and the token that cancels
    /// it.
    ///
    /// The new context keeps the notification channel, the client, the
    /// connection, and the extensions of this context. It drops the progress
    /// token and the request metadata of an earlier request. A host that
    /// drives a server handler without a transport uses it with
    /// [`handle_request`](crate::handle_request): a cancelled token cancels
    /// the request, as `notifications/cancelled` from a client does.
    #[must_use]
    pub fn for_request(&self, request_id: schema::RequestId, cancel: CancellationToken) -> Self {
        let mut ctx = self.clone();
        ctx.request_id = Some(request_id);
        ctx.scope = self.scope.for_request(cancel);
        ctx.request_meta = None;
        ctx.held = None;
        ctx.input = None;
        ctx
    }

    /// Send the messages of the current legacy request to `stream`.
    pub(crate) fn with_request_stream(&self, stream: RequestStream) -> Self {
        let mut ctx = self.clone();
        if let ClientPeer::Remote { requests } = &mut ctx.peer {
            *requests = requests.through(stream.clone());
        }
        ctx.scope.outlet = Outlet::Request(stream);
        ctx
    }

    /// Create the context of one dispatch of the current request, with the
    /// progress token and the other fields of its `_meta`.
    pub(crate) fn for_dispatch(&self, meta: Option<&schema::RequestMeta>) -> Self {
        let mut ctx = self.clone();
        ctx.scope = self.scope.reopened();
        if let Some(meta) = meta {
            if let Some(token) = &meta.progress_token {
                ctx.scope.set_progress_token(token.clone());
            }
            if !meta.other.is_empty() {
                ctx.request_meta = Some(Arc::new(meta.other.clone()));
            }
        }
        ctx
    }

    /// Drop the log level of the current request, so that it receives no log
    /// messages.
    pub(crate) fn without_logs(&mut self) {
        if let Some(request) = &mut self.scope.request {
            Arc::make_mut(request).log_level = None;
        }
    }

    /// Create a new context whose asks for client input go to `held`.
    pub(crate) fn with_held(&self, held: Arc<Held>) -> Self {
        let mut ctx = self.clone();
        ctx.held = Some(held);
        ctx
    }

    /// Create a new context that carries the answers and the state of a retry.
    pub(crate) fn with_input(
        &self,
        responses: schema::InputResponses,
        state: Option<String>,
    ) -> Self {
        let mut ctx = self.clone();
        ctx.input = Some(Arc::new(Input { responses, state }));
        ctx
    }

    /// Decode the answer to the input request `key`, or return `None` when
    /// the current request carries none.
    ///
    /// A handler of `tools/call`, `prompts/get`, or `resources/read` that
    /// keeps nothing between the rounds asks for input with an
    /// [`InputRequiredResult`](schema::InputRequiredResult), which converts
    /// into an [`Error`]. The client then sends the request again, with the
    /// answers and with the state of [`Self::input_state`], and the handler
    /// runs from its start.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InputRejected`] when the answer does not decode as
    /// `T`.
    pub fn input<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        self.input
            .as_ref()
            .and_then(|input| input.responses.get::<T>(key))
            .transpose()
            .map_err(|error| Error::InputRejected(format!("the answer `{key}`: {error}")))
    }

    /// Decode the state that the handler gave to its input-required result
    /// with [`with_state`](schema::InputRequiredResult::with_state), or return
    /// `None` when the current request carries none.
    ///
    /// The state passes through the client, which can read it but not change
    /// it: tmcp refuses a request whose state was changed, has expired, or
    /// belongs to another method, other params, or another principal. A client
    /// can leave the state out, so a handler must not trust its absence.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InputRejected`] when the state does not decode as `S`.
    pub fn input_state<S: DeserializeOwned>(&self) -> Result<Option<S>> {
        self.input
            .as_ref()
            .and_then(|input| input.state.as_deref())
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| Error::InputRejected(format!("the state: {error}")))
    }

    /// Create a new context for a request with the protocol context
    /// `request`.
    ///
    /// A transport sets it for each request. A host that drives a handler
    /// without a transport sets it to serve a modern request.
    #[must_use]
    pub fn with_request_context(&self, request: RequestContext) -> Self {
        let mut ctx = self.clone();
        ctx.scope.request = Some(Arc::new(request));
        ctx
    }

    /// Return the protocol context of the current request: its version and
    /// the client capabilities and identity that apply to it.
    #[must_use]
    pub fn request_context(&self) -> Option<&RequestContext> {
        self.scope.request.as_deref()
    }

    /// Return the era of the current request. A context without a request
    /// context has the era of its connection; for an in-process host that sets
    /// none, that is legacy.
    #[must_use]
    pub fn era(&self) -> schema::Era {
        self.request_context()
            .map_or_else(|| self.shared.era(), RequestContext::era)
    }

    /// Return the capabilities that the client declared for the current
    /// request, if known.
    #[must_use]
    pub fn client_capabilities(&self) -> Option<&schema::ClientCapabilities> {
        self.request_context()
            .map(|request| &request.client_capabilities)
    }

    /// Return whether the client declared the extension `id` for the current
    /// request.
    #[must_use]
    pub fn client_supports_extension(&self, id: &str) -> bool {
        self.client_capabilities()
            .is_some_and(|capabilities| capabilities.supports_extension(id))
    }

    /// Return whether the current request may be answered with a task: a
    /// modern request whose client declared the Tasks extension.
    #[must_use]
    pub fn accepts_tasks(&self) -> bool {
        self.era() == schema::Era::Modern && self.client_supports_extension(schema::TASKS_EXTENSION)
    }

    /// Check that the client declared `required` for the current request.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingClientCapability`] with the capabilities that
    /// the client lacks. A context without a request context lacks nothing.
    pub fn require_client_capability(&self, required: &schema::ClientCapabilities) -> Result<()> {
        self.request_context()
            .map_or(Ok(()), |request| request.require_capability(required))
    }

    /// Return the legacy-only operations of this context, or `None` on a
    /// modern request.
    ///
    /// The legacy era lets a server send requests to its client. The modern
    /// era does not, so a caller handles the `None` case. The legacy-only
    /// operations go away with the support for the legacy era.
    #[must_use]
    pub fn legacy(&self) -> Option<LegacyCtx<'_>> {
        (self.era() == schema::Era::Legacy).then(|| LegacyCtx::new(self))
    }

    /// Return whether the current request has been cancelled.
    ///
    /// A handler that asked for client input on a modern request follows the
    /// retry that it answers now. It counts as cancelled when no retry can
    /// come any more.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        match &self.held {
            Some(held) => held.is_cancelled(),
            None => self.scope.is_cancelled(),
        }
    }

    /// Wait until the current request is cancelled.
    ///
    /// A client cancels a request with `notifications/cancelled`, or over HTTP
    /// when it closes the response stream. A host without a transport cancels
    /// the token of [`Self::for_request`]. A context without a request never
    /// resolves this future.
    ///
    /// Cancellation does not drop the handler: a handler with long work waits
    /// for this future beside it, and returns early. Its result then goes
    /// nowhere.
    pub async fn cancelled(&self) {
        match &self.held {
            Some(held) => held.cancelled().await,
            None => self.scope.cancelled().await,
        }
    }

    /// Return the error of a request that was cancelled.
    pub(crate) fn cancelled_error(&self) -> Error {
        Error::Cancelled {
            request_id: self
                .request_id
                .as_ref()
                .map_or_else(String::new, ToString::to_string),
        }
    }

    /// Wait until connection input ends or the server stops this connection.
    ///
    /// Stream EOF includes a client's write-side half-close. Handlers may use
    /// this signal to abandon work that needs a connected client. It does not
    /// mark requests cancelled or suppress responses: handlers that ignore it
    /// can still finish and respond after EOF. Notification-only and
    /// in-process contexts have no connection and never resolve this future.
    pub async fn connection_closed(&self) {
        self.shared.closed.cancelled().await;
    }

    /// Create a new context with a specific progress token.
    #[must_use]
    pub fn with_progress_token(&self, token: impl Into<schema::ProgressToken>) -> Self {
        let mut ctx = self.clone();
        ctx.scope.set_progress_token(token.into());
        ctx
    }

    /// Create a new context carrying the request's other `_meta` fields.
    ///
    /// A protocol extension reads its own key from this map. The progress
    /// token stays on [`Self::progress_token`].
    #[must_use]
    pub fn with_request_meta(&self, meta: Map<String, Value>) -> Self {
        let mut ctx = self.clone();
        ctx.request_meta = Some(Arc::new(meta));
        ctx
    }

    /// Return one `_meta` field the client sent with the active request.
    #[must_use]
    pub fn request_meta(&self, key: &str) -> Option<&Value> {
        self.request_meta.as_ref()?.get(key)
    }

    /// Return the progress token for this request, if present.
    #[must_use]
    pub fn progress_token(&self) -> Option<schema::ProgressToken> {
        self.current_scope()?.progress_token().cloned()
    }

    /// Report one more step of progress on the current request, with a message
    /// for the user.
    ///
    /// Progress is best-effort: nothing is sent when the client did not ask for
    /// it, or when its queue is full.
    pub fn send_progress(&self, message: &str) {
        self.send_progress_update(None, Some(message));
    }

    /// Report one more step of progress on the current request, out of
    /// `total` steps when the number is known.
    ///
    /// Progress is best-effort, as for [`Self::send_progress`].
    pub fn send_progress_update(&self, total: Option<f64>, message: Option<&str>) {
        if let Some(scope) = self.current_scope()
            && let Err(error) = scope.send_progress(total, message)
        {
            debug!("Progress was not sent: {error}");
        }
    }

    /// Send a structured logging notification without a logger name.
    ///
    /// [`Self::notify`] says which messages the client receives.
    ///
    /// # Errors
    ///
    /// Returns an error if `data` cannot be serialized or the notification
    /// queue is full.
    pub fn send_log(&self, level: schema::LoggingLevel, data: impl Serialize) -> Result<()> {
        self.send_log_inner(level, None, data)
    }

    /// Send a structured logging notification with a logger name.
    ///
    /// # Errors
    ///
    /// Returns an error if `data` cannot be serialized or the notification
    /// queue is full.
    pub fn send_log_from(
        &self,
        level: schema::LoggingLevel,
        logger: impl Into<String>,
        data: impl Serialize,
    ) -> Result<()> {
        self.send_log_inner(level, Some(logger.into()), data)
    }

    /// Serialize and emit one structured logging notification.
    fn send_log_inner(
        &self,
        level: schema::LoggingLevel,
        logger: Option<String>,
        data: impl Serialize,
    ) -> Result<()> {
        let data = serde_json::to_value(data).map_err(|err| Error::JsonParse {
            message: err.to_string(),
        })?;
        self.notify(schema::ServerNotification::logging_message(
            level, logger, data,
        ))
    }

    /// Return per-request transport extensions.
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Create a new context with request-scoped extensions.
    ///
    /// A transport sets the extensions of each request, such as the parts of
    /// an HTTP request. A host without a transport can set its own values.
    #[must_use]
    pub fn with_extensions(&self, extensions: Extensions) -> Self {
        let mut ctx = self.clone();
        ctx.extensions = extensions;
        ctx
    }

    /// Send a request to the client and wait for response.
    async fn request<T>(&self, request: schema::ServerRequest) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.request_with_timeout(request, None).await
    }

    /// Send a request to the client and wait for its response, with
    /// `timeout` as its deadline, or the default deadline for `None`.
    pub(crate) async fn request_with_timeout<T>(
        &self,
        request: schema::ServerRequest,
        timeout: Option<Duration>,
    ) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        if self.era() == schema::Era::Modern {
            let input = input_request(&request)?;
            if matches!(self.peer, ClientPeer::Remote { .. }) {
                return self.ask(input, timeout).await;
            }
            self.require_client_capability(&input.required_capabilities())?;
        }
        let answer = async {
            match &self.peer {
                ClientPeer::Remote { requests } => requests.request(&request, timeout).await,
                ClientPeer::InProcess(client) => {
                    let response = client.dispatch(request_body(&request)?, timeout).await?;
                    RequestHandler::decode_response(request.method(), false, response)
                }
            }
        };
        tokio::select! {
            answer = answer => answer,
            // The dropped request tells the client that nobody waits for it.
            () = self.cancelled() => Err(self.cancelled_error()),
        }
    }

    /// Return whether tmcp can send a request for input to the client, so that
    /// an explicit input-required result needs no retry.
    pub(crate) fn can_ask_directly(&self) -> bool {
        self.era() == schema::Era::Legacy || matches!(self.peer, ClientPeer::InProcess(_))
    }

    /// Ask the client for input on a modern request, through the held handler
    /// of the request, and wait for the answer.
    async fn ask<T>(&self, input: schema::InputRequest, deadline: Option<Duration>) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let method = input.method();
        let Some(held) = &self.held else {
            return Err(Error::InputNotAllowed {
                method: method.to_owned(),
            });
        };
        if self.shared.closed.is_cancelled() {
            return Err(Error::ConnectionClosed);
        }
        if let Some(scope) = held.current()
            && let Some(request) = &scope.request
        {
            request.require_capability(&input.required_capabilities())?;
        }
        let timeout_ms = deadline.map_or(DEFAULT_TIMEOUT_MS, timeout_millis);
        // A deadline past the range of `Instant` is no deadline in practice.
        let deadline = (timeout_ms != NO_TIMEOUT_MS)
            .then(|| Instant::now().checked_add(Duration::from_millis(timeout_ms)))
            .flatten();
        let answer = held.ask(input, deadline);
        let answer = match deadline {
            None => answer.await,
            Some(deadline) => timeout_at(deadline, answer)
                .await
                .map_err(|_| Error::Timeout {
                    request_id: Some(format!("{method} input")),
                    timeout_ms,
                })?,
        };
        let answer = answer.map_err(|_| {
            if self.shared.closed.is_cancelled() {
                Error::ConnectionClosed
            } else {
                Error::Cancelled {
                    request_id: format!("{method} input"),
                }
            }
        })?;
        serde_json::from_value(answer)
            .map_err(|error| Error::InputRejected(format!("the answer to {method}: {error}")))
    }

    /// Send a custom request to a legacy client, for
    /// [`LegacyCtx::send_request`].
    pub(crate) async fn send_custom_request<T>(&self, request: CustomRequest) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let (body, timeout_override, payload_limit) = request.prepare()?;
        let method = body.method.clone();
        let response = match &self.peer {
            ClientPeer::Remote { requests } => {
                requests
                    .prepare_raw(body, timeout_override)
                    .send()
                    .await?
                    .await?
            }
            ClientPeer::InProcess(client) => client.dispatch(body, timeout_override).await?,
        };
        if let schema::JSONRPCResponse::Result(result) = &response {
            check_payload(&method, &result.result, payload_limit)?;
        }
        RequestHandler::decode_response(&method, false, response)
    }

    /// Send a ping request to a legacy client, for [`LegacyCtx::ping`].
    pub(crate) async fn ping_client(&self) -> Result<()> {
        let _: schema::EmptyResult = self.request(schema::ServerRequest::ping()).await?;
        Ok(())
    }

    /// Ask the client to create a message with its model.
    ///
    /// [`Self::elicit`] says where a handler can ask, and how the wait ends.
    pub async fn create_message(
        &self,
        params: schema::CreateMessageParams,
    ) -> Result<schema::CreateMessageResult> {
        self.request(schema::ServerRequest::create_message(params))
            .await
    }

    /// Ask the client to create a message with its model, with `timeout` as
    /// the deadline of the request in place of the default of 30 seconds.
    ///
    /// A slow model, or a person who approves the request, can need more time.
    /// [`Self::elicit_with_timeout`] says what a zero duration means.
    pub async fn create_message_with_timeout(
        &self,
        params: schema::CreateMessageParams,
        timeout: Duration,
    ) -> Result<schema::CreateMessageResult> {
        self.request_with_timeout(schema::ServerRequest::create_message(params), Some(timeout))
            .await
    }

    /// Ask the client for its filesystem roots.
    ///
    /// [`Self::elicit`] says where a handler can ask, and how the wait ends.
    pub async fn list_roots(&self) -> Result<schema::ListRootsResult> {
        self.request(schema::ServerRequest::list_roots()).await
    }

    /// Ask the client for user input, and wait for the answer.
    ///
    /// The code is the same in both eras. A legacy client gets a request. A
    /// modern client gets an input-required result, and sends the answer with
    /// a retry of its request. The handler waits meanwhile in this process, so
    /// the retry must reach it. From the retry on, the progress, the log
    /// messages, and the cancellation of this context are those of the retry.
    ///
    /// The deadline is 30 seconds. [`Self::elicit_with_timeout`] sets another
    /// one, which a person needs for most forms.
    ///
    /// A server keeps at most 256 handlers that wait for one principal. All
    /// clients of an HTTP server without authentication count as one, so one of
    /// them can take every place, and an ask then fails. Such a server returns
    /// an [`InputRequiredResult`](schema::InputRequiredResult) instead, as
    /// [`Self::input`] describes: no handler waits for its answer.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InputNotAllowed`] on a modern request other than
    /// `tools/call`, `prompts/get`, and `resources/read`,
    /// [`Error::MissingClientCapability`] when a modern client did not declare
    /// the capability, [`Error::Timeout`] past the deadline,
    /// [`Error::Cancelled`] when no retry can bring the answer any more, and
    /// [`Error::ConnectionClosed`] when the connection ends.
    pub async fn elicit(
        &self,
        params: schema::ElicitRequestParams,
    ) -> Result<schema::ElicitResult> {
        self.request(schema::ServerRequest::elicit(params)).await
    }

    /// Ask the client for user input, with `timeout` as the deadline of the
    /// request in place of the default of 30 seconds.
    ///
    /// A person answers an elicitation, so a server can wait longer than for
    /// a machine. A zero duration disables the deadline: cancellation and the
    /// end of the connection still end the wait. A request past its deadline
    /// fails with [`Error::Timeout`].
    pub async fn elicit_with_timeout(
        &self,
        params: schema::ElicitRequestParams,
        timeout: Duration,
    ) -> Result<schema::ElicitResult> {
        self.request_with_timeout(schema::ServerRequest::elicit(params), Some(timeout))
            .await
    }
}

/// Return `request` as a request for client input of a modern request.
fn input_request(request: &schema::ServerRequest) -> Result<schema::InputRequest> {
    Ok(match request {
        schema::ServerRequest::Elicit(params) => schema::InputRequest::Elicit(params.clone()),
        schema::ServerRequest::CreateMessage(params) => {
            schema::InputRequest::CreateMessage(params.clone())
        }
        schema::ServerRequest::ListRoots { _meta } => {
            schema::InputRequest::ListRoots(_meta.clone().map(|meta| meta.other))
        }
        schema::ServerRequest::Ping { .. } => {
            return Err(Error::InputNotAllowed {
                method: request.method().to_owned(),
            });
        }
    })
}

/// Convert a bounded notification queue error into the crate error type.
fn notification_send_error<T>(err: &TrySendError<T>) -> Error {
    match err {
        TrySendError::Full(_) => Error::Transport("Notification queue full".into()),
        TrySendError::Closed(_) => Error::ConnectionClosed,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Barrier, mpsc::channel},
        thread,
    };

    use tokio::{
        sync::mpsc,
        task::yield_now,
        time::{Duration, timeout},
    };

    use super::*;
    use crate::schema::{LoggingLevel, ProgressToken, ServerNotification};

    #[test]
    fn progress_without_token_is_noop() {
        let (notification_tx, mut notification_rx) = mpsc::channel(1);
        let ctx = ServerCtx::notification_only(notification_tx);

        ctx.send_progress("hidden");

        assert!(notification_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn progress_with_total_uses_request_token_and_counter() {
        let (notification_tx, mut notification_rx) = mpsc::channel(2);
        let ctx = ServerCtx::notification_only(notification_tx)
            .with_progress_token(ProgressToken::String("progress-1".to_owned()));

        ctx.send_progress_update(Some(2.0), Some("halfway"));

        let notification = notification_rx.recv().await.expect("notification");
        let ServerNotification::Progress {
            progress_token,
            progress,
            total,
            message,
            _meta: _,
        } = notification
        else {
            panic!("expected progress notification");
        };
        assert!(matches!(progress_token, ProgressToken::String(token) if token == "progress-1"));
        assert_eq!(progress, 1.0);
        assert_eq!(total, Some(2.0));
        assert_eq!(message.as_deref(), Some("halfway"));
    }

    #[tokio::test]
    async fn send_log_from_emits_structured_logging_message() {
        let (notification_tx, mut notification_rx) = mpsc::channel(2);
        let ctx = ServerCtx::notification_only(notification_tx);

        ctx.send_log_from(
            LoggingLevel::Info,
            "test",
            serde_json::json!({ "event": "ready" }),
        )
        .expect("send log");

        let notification = notification_rx.recv().await.expect("notification");
        let ServerNotification::LoggingMessage {
            level,
            logger,
            data,
            _meta: _,
        } = notification
        else {
            panic!("expected logging notification");
        };
        assert_eq!(level, LoggingLevel::Info);
        assert_eq!(logger.as_deref(), Some("test"));
        assert_eq!(data["event"], "ready");
    }

    #[tokio::test]
    async fn notification_only_context_has_no_request_transport() {
        let (notification_tx, mut notification_rx) = mpsc::channel(2);
        let ctx = ServerCtx::notification_only(notification_tx);

        ctx.notify(ServerNotification::logging_message(
            LoggingLevel::Info,
            None,
            serde_json::json!({"event": "ready"}),
        ))
        .expect("send notification");
        assert!(notification_rx.recv().await.is_some());

        assert!(matches!(
            ctx.legacy().expect("a connection context is legacy").ping().await,
            Err(Error::Transport(message)) if message == "Not connected"
        ));
    }

    #[tokio::test]
    async fn cancellation_wakes_current_and_late_waiters() {
        let (notification_tx, _notification_rx) = mpsc::channel(1);
        let in_flight = InFlight::default();
        let request_id = schema::RequestId::String("waiters".to_owned());
        let cancel = in_flight.begin(&request_id).expect("a new request");
        let ctx =
            ServerCtx::notification_only(notification_tx).for_request(request_id.clone(), cancel);

        timeout(Duration::from_millis(100), async {
            tokio::join!(ctx.cancelled(), ctx.cancelled(), async {
                yield_now().await;
                in_flight.cancel(&request_id);
            });
            ctx.cancelled().await;
        })
        .await
        .expect("all cancellation waiters wake");
        assert!(ctx.is_cancelled());
        assert!(in_flight.finish(&request_id));
    }

    #[test]
    fn a_late_cancellation_is_ignored_and_a_repeated_id_refused() {
        let in_flight = InFlight::default();
        let request_id = schema::RequestId::Number(7);
        let cancel = in_flight.begin(&request_id).expect("a new request");
        assert!(in_flight.begin(&request_id).is_none());
        assert!(!in_flight.finish(&request_id));

        in_flight.cancel(&request_id);

        assert!(!cancel.is_cancelled());
        assert!(in_flight.0.lock().expect("lock").is_empty());
        assert!(in_flight.begin(&request_id).is_some());
    }

    #[tokio::test]
    async fn a_request_context_takes_the_cancellation_of_the_host() {
        let (notification_tx, _notification_rx) = mpsc::channel(1);
        let connection = ServerCtx::notification_only(notification_tx)
            .with_progress_token(ProgressToken::String("earlier".to_owned()));
        let cancel = CancellationToken::new();
        let ctx = connection.for_request(schema::RequestId::Number(3), cancel.clone());

        assert_eq!(ctx.request_id(), Some(&schema::RequestId::Number(3)));
        assert!(ctx.progress_token().is_none());
        assert!(!ctx.is_cancelled());
        cancel.cancel();
        timeout(Duration::from_millis(100), ctx.cancelled())
            .await
            .expect("the host token cancels the request");
        assert!(ctx.is_cancelled());
        assert!(!connection.is_cancelled());
    }

    #[tokio::test]
    async fn client_cancellation_reaches_only_its_request() {
        let (notification_tx, _notification_rx) = mpsc::channel(1);
        let connection = ClientCtx::new(notification_tx);
        let closed = CancellationToken::new();
        let first = connection.begin_request(&schema::RequestId::Number(1), &closed);
        let second = connection.begin_request(&schema::RequestId::Number(2), &closed);

        connection.mark_cancelled(&schema::RequestId::Number(1));

        timeout(Duration::from_millis(100), first.cancelled())
            .await
            .expect("the cancelled request wakes");
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        assert_eq!(second.request_id(), Some(&schema::RequestId::Number(2)));
        assert!(first.finish_request());
        assert!(!second.finish_request());
    }

    #[tokio::test]
    async fn connection_shutdown_wakes_current_and_late_waiters_without_cancelling_requests() {
        let (tx, _rx) = mpsc::channel(1);
        let id = schema::RequestId::String("pending".into());
        let ctx = ServerCtx::notification_only(tx).for_request(id, CancellationToken::new());
        let closed = ctx.shared.closed.clone();
        timeout(Duration::from_secs(1), async {
            tokio::join!(ctx.connection_closed(), ctx.connection_closed(), async {
                yield_now().await;
                closed.cancel();
            });
            ctx.connection_closed().await;
        })
        .await
        .expect("all connection waiters wake");
        assert!(!ctx.is_cancelled());
    }

    /// The rounds of the race between a cancellation and the finish of a
    /// request.
    const RACE_ROUNDS: i64 = 20_000;

    #[test]
    fn a_cancellation_and_the_finish_of_a_request_have_one_order() {
        // A response is suppressed exactly when the cancellation reached the
        // handler. Each round races one cancellation against the finish of
        // its request on two threads.
        let in_flight = InFlight::default();
        let (ids_tx, ids_rx) = channel::<schema::RequestId>();
        let barrier = Arc::new(Barrier::new(2));
        let canceller = thread::spawn({
            let in_flight = in_flight.clone();
            let barrier = Arc::clone(&barrier);
            move || {
                for request_id in ids_rx {
                    barrier.wait();
                    in_flight.cancel(&request_id);
                    barrier.wait();
                }
            }
        });

        let mut suppressed_rounds = 0;
        for round in 0..RACE_ROUNDS {
            let request_id = schema::RequestId::Number(round);
            let cancel = in_flight.begin(&request_id).expect("a new request");
            ids_tx.send(request_id.clone()).expect("canceller");
            barrier.wait();
            let suppressed = in_flight.finish(&request_id);
            barrier.wait();
            assert_eq!(
                suppressed,
                cancel.is_cancelled(),
                "round {round}: the response and the cancellation disagree"
            );
            suppressed_rounds += usize::from(suppressed);
        }
        drop(ids_tx);
        canceller.join().expect("canceller");
        // Both orders occur, so the rounds race.
        assert!(suppressed_rounds > 0);
        assert!(suppressed_rounds < RACE_ROUNDS as usize);
    }

    #[test]
    fn request_meta_keeps_extension_fields_beside_the_progress_token() {
        let (tx, _rx) = mpsc::channel(1);
        let ctx = ServerCtx::notification_only(tx);
        assert_eq!(ctx.request_meta("verber/call"), None);

        let mut meta = Map::new();
        meta.insert(
            "verber/call".to_owned(),
            serde_json::json!({ "version": 1 }),
        );
        let ctx = ctx
            .with_progress_token(schema::ProgressToken::String("token".to_owned()))
            .with_request_meta(meta);

        assert_eq!(
            ctx.request_meta("verber/call"),
            Some(&serde_json::json!({ "version": 1 }))
        );
        assert_eq!(ctx.request_meta("other"), None);
        assert!(matches!(
            ctx.progress_token(),
            Some(schema::ProgressToken::String(token)) if token == "token"
        ));
    }
}
