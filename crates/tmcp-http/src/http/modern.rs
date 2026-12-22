//! The modern (2026-07-28) request path of the HTTP server: one POST for
//! each request, without a session.
//!
//! The server checks that the mirrored headers match the body, serves the
//! request on the shared endpoint, and answers with a JSON body, or with an
//! SSE stream when the request emits notifications before its response. A
//! `subscriptions/listen` request keeps its stream open. A client that closes
//! its POST cancels the request.

use std::{
    convert::Infallible, future::ready, pin::pin, result::Result as StdResult, sync::Arc,
    time::Duration,
};

use axum::{
    Json,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, request::Parts},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::{FutureExt as _, Stream, future::BoxFuture};
use serde_json::Map;
use tmcp::{
    Error, ModernEndpoint, ParamHeaders, RequestContext, RequestPrincipal, Result, Server,
    SubscriptionSink, error_response, notification_message,
    schema::{
        Era, HEADER_MISMATCH, JSONRPC_VERSION, JSONRPCMessage, JSONRPCRequest, JSONRPCResponse,
        JSONRPCResult, JSONRPCResultResponse, MCP_PARAM_HEADER_PREFIX, METHOD_NOT_FOUND,
        MISSING_REQUIRED_CLIENT_CAPABILITY, ProtocolVersion, ServerNotification,
        SupportedProtocolVersions, UNSUPPORTED_PROTOCOL_VERSION, subscription_meta,
    },
};
use tokio::{select, sync::mpsc, time::sleep};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    headers::{PROTOCOL_VERSION, decode_header_value, mirrored_name},
    validation::unanswerable,
};
use crate::auth::server::AuthInfo;

/// How long a silent request can take before its response becomes a stream.
/// An error after this time cannot set the status of the response any more;
/// without a limit, a client would see no sign of life from a long request.
const RESPONSE_GRACE: Duration = Duration::from_secs(1);
/// How many notifications of one request wait for its stream.
const NOTIFICATION_BUFFER: usize = 256;

/// The method that opens a subscription.
const LISTEN: &str = "subscriptions/listen";

/// Serves the modern requests of a server.
#[derive(Clone)]
pub struct ModernRequests {
    /// The endpoint that serves every request.
    endpoint: Arc<Endpoint>,
    /// How often a silent response stream sends a keep-alive.
    keep_alive: Duration,
    /// Fires when the server stops, which ends the requests.
    shutdown: CancellationToken,
}

impl ModernRequests {
    /// Serve the modern requests of `server` until `shutdown` fires.
    pub fn new(server: &Server, keep_alive: Duration, shutdown: CancellationToken) -> Self {
        Self {
            endpoint: Arc::new(Endpoint::new(server)),
            keep_alive,
            shutdown,
        }
    }

    /// Route a request: `None` for a request without a protocol version in
    /// `_meta`, and else its context or the error that answers it.
    pub fn route(&self, request: &JSONRPCRequest) -> Option<Result<RequestContext>> {
        self.endpoint.inner.route(request)
    }

    /// Send a server-wide notification to the open subscriptions.
    pub fn notify(&self, notification: &ServerNotification) {
        self.endpoint.notify(notification);
    }

    /// End the subscriptions with their results.
    pub async fn shutdown(&self) {
        self.endpoint.shutdown().await;
    }

    /// Serve the POST of one routed request.
    pub async fn post(
        &self,
        parts: Parts,
        request: JSONRPCRequest,
        routed: Result<RequestContext>,
    ) -> Response {
        let id = request.id.clone();
        let checked = check_headers(&parts.headers, &request)
            .and_then(|params| routed.map(|context| (context, params)));
        let (context, param_headers) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                let status = match error {
                    Error::MethodNotFound(_) => StatusCode::NOT_FOUND,
                    _ => StatusCode::BAD_REQUEST,
                };
                return json(status, error_response(Era::Modern, id, error));
            }
        };

        let listens = request.request.method == LISTEN;
        let principal = parts
            .extensions
            .get::<AuthInfo>()
            .map(|info| RequestPrincipal(info.subject.clone()));
        let (notifications_tx, mut notifications) = mpsc::channel(NOTIFICATION_BUFFER);
        let cancel = CancellationToken::new();
        // Dropping this future or the response stream cancels the request.
        let guard = cancel.clone().drop_guard();
        // The request runs on its own task, as on a stream transport, so that
        // the handler of a cancelled request can finish its cleanup.
        let endpoint = Arc::clone(&self.endpoint);
        let task = tokio::spawn(async move {
            endpoint
                .serve(ModernRequest {
                    request,
                    context,
                    principal,
                    param_headers,
                    extensions: parts.extensions,
                    cancel,
                    notifications: notifications_tx,
                })
                .await
        });
        let shutdown = self.shutdown.clone();
        let mut response = async move {
            select! {
                biased;
                served = task => served.unwrap_or_else(|error| {
                    let error = Error::InternalError(format!("the request failed: {error}"));
                    error_response(Era::Modern, id.clone(), error)
                }),
                // The endpoint ends a subscription, with its result.
                () = shutdown.cancelled(), if !listens => {
                    let error = Error::InternalError("the server stopped".to_owned());
                    error_response(Era::Modern, id.clone(), error)
                }
            }
        }
        .boxed();

        // Only a JSON response has a status that names its error, so wait for
        // the response, unless a notification needs a stream before it.
        let first = select! {
            biased;
            Some(first) = notifications.recv() => Some(first),
            served = &mut response => match notifications.try_recv() {
                Ok(first) => {
                    response = ready(served).boxed();
                    Some(first)
                }
                Err(_) => return json(status_of(&served), served),
            },
            () = sleep(RESPONSE_GRACE) => None,
        };
        let stream = sse_stream(first, notifications, response, guard);
        (
            [(
                HeaderName::from_static("x-accel-buffering"),
                HeaderValue::from_static("no"),
            )],
            Sse::new(stream).keep_alive(KeepAlive::new().interval(self.keep_alive)),
        )
            .into_response()
    }
}

/// Return the SSE stream of a request: its notifications in order, and its
/// response, which ends it. Dropping the stream drops `guard`, which cancels
/// the request.
fn sse_stream(
    first: Option<ServerNotification>,
    mut notifications: mpsc::Receiver<ServerNotification>,
    mut response: BoxFuture<'static, JSONRPCResponse>,
    guard: DropGuard,
) -> impl Stream<Item = StdResult<Event, Infallible>> {
    async_stream::stream! {
        let _guard = guard;
        if let Some(first) = first {
            yield Ok(notification_event(&first));
        }
        let response = loop {
            select! {
                biased;
                Some(notification) = notifications.recv() => {
                    yield Ok(notification_event(&notification));
                }
                response = &mut response => break response,
            }
        };
        while let Ok(notification) = notifications.try_recv() {
            yield Ok(notification_event(&notification));
        }
        yield Ok(event(&JSONRPCMessage::Response(response)));
    }
}

/// Refuse a message that belongs neither to the modern era nor to a session.
///
/// An `initialize` gets an error that names the supported versions, the only
/// diagnostic that a legacy client can show. Any other request lacks the
/// modern protocol fields. The modern era defines no notification from a
/// client to an HTTP server, and forbids responses.
pub fn refuse(versions: &SupportedProtocolVersions, message: &JSONRPCMessage) -> Response {
    let JSONRPCMessage::Request(request) = message else {
        return unanswerable("only a legacy session takes a notification or a response");
    };
    let error = if request.request.method == "initialize" {
        let requested = request
            .request
            .params
            .as_ref()
            .and_then(|params| params.other.get("protocolVersion"))
            .and_then(|version| version.as_str())
            .unwrap_or("none")
            .to_owned();
        Error::UnsupportedProtocolVersion {
            supported: versions
                .as_slice()
                .iter()
                .map(|version| version.as_str().to_owned())
                .collect(),
            requested,
        }
    } else {
        Error::InvalidParams(
            "the request has no io.modelcontextprotocol/protocolVersion in _meta, and belongs to \
             no legacy session"
                .to_owned(),
        )
    };
    json(
        StatusCode::BAD_REQUEST,
        error_response(Era::Modern, request.id.clone(), error),
    )
}

/// One request for the endpoint.
struct ModernRequest {
    /// The request.
    request: JSONRPCRequest,
    /// Its protocol context.
    context: RequestContext,
    /// The authenticated principal that sent it.
    principal: Option<RequestPrincipal>,
    /// The decoded `Mcp-Param-*` headers.
    param_headers: ParamHeaders,
    /// The extensions of the HTTP request.
    extensions: http::Extensions,
    /// Cancels the request.
    cancel: CancellationToken,
    /// Takes the notifications of the request, in order. A subscription
    /// starts with its acknowledgment.
    notifications: mpsc::Sender<ServerNotification>,
}

/// The server endpoint, in the form that this transport uses.
struct Endpoint {
    /// The endpoint of the server.
    inner: ModernEndpoint,
    /// Ends the subscriptions.
    closing: CancellationToken,
}

impl Endpoint {
    /// Create the endpoint of `server`.
    fn new(server: &Server) -> Self {
        Self {
            inner: ModernEndpoint::new(server),
            closing: CancellationToken::new(),
        }
    }

    /// Send a server-wide notification to the open subscriptions.
    fn notify(&self, notification: &ServerNotification) {
        self.inner.route_notification(notification);
    }

    /// End the subscriptions with their results.
    async fn shutdown(&self) {
        self.closing.cancel();
    }

    /// Serve one request.
    async fn serve(&self, call: ModernRequest) -> JSONRPCResponse {
        let ModernRequest {
            request,
            context,
            principal,
            param_headers,
            mut extensions,
            cancel,
            notifications,
        } = call;
        if let Some(principal) = principal {
            extensions.insert(principal);
        }
        extensions.insert(param_headers);
        if request.request.method != LISTEN {
            return self
                .inner
                .serve(request, context, extensions, cancel, notifications)
                .await;
        }

        // The endpoint sends the acknowledgment and the changes of a
        // subscription on two channels.
        let id = request.id.clone();
        let (own_tx, mut own) = mpsc::channel(1);
        let (sink, mut changes) = mpsc::unbounded_channel();
        extensions.insert(SubscriptionSink(sink));
        let mut serving =
            pin!(
                self.inner
                    .serve(request, context, extensions, cancel.clone(), own_tx)
            );
        loop {
            let copies = select! {
                biased;
                () = self.closing.cancelled() => {
                    cancel.cancel();
                    serving.await;
                    return JSONRPCResponse::Result(JSONRPCResultResponse {
                        jsonrpc: JSONRPC_VERSION.to_owned(),
                        id: id.clone(),
                        result: JSONRPCResult {
                            _meta: Some(subscription_meta(&id)),
                            other: Map::from_iter([("resultType".to_owned(), "complete".into())]),
                        },
                    });
                }
                Some(acknowledgment) = own.recv() => self.inner.route_notification(&acknowledgment),
                Some(change) = changes.recv() => vec![change],
                response = &mut serving => return response,
            };
            for copy in copies {
                if notifications.try_send(copy).is_err() {
                    // The client does not read its stream. It sees the
                    // stream end, and can subscribe again.
                    cancel.cancel();
                    return serving.await;
                }
            }
        }
    }
}

/// Return the value of a header that a client sends at most once.
///
/// # Errors
///
/// Returns a header mismatch for a repeated header, because an intermediary
/// may have read another of its values, and for a value that is not visible
/// ASCII.
fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(Error::HeaderMismatch(format!(
            "the {name} header is repeated"
        )));
    }
    value
        .to_str()
        .map(Some)
        .map_err(|_| Error::HeaderMismatch(format!("the {name} header has invalid characters")))
}

/// Return the decoded value of a header that may have the Base64 form.
fn decoded_header(headers: &HeaderMap, name: &str) -> Result<Option<String>> {
    single_header(headers, name)?
        .map(|value| {
            decode_header_value(value).ok_or_else(|| {
                Error::HeaderMismatch(format!("the {name} header is not valid Base64"))
            })
        })
        .transpose()
}

/// Check that a header mirrors the value `body` of a request body.
fn check_mirrored(name: &str, header: Option<&str>, body: &str) -> Result<()> {
    match header {
        Some(header) if header == body => Ok(()),
        Some(header) => Err(Error::HeaderMismatch(format!(
            "{name} header value '{header}' does not match body value '{body}'"
        ))),
        None => Err(Error::HeaderMismatch(format!(
            "the {name} header is missing"
        ))),
    }
}

/// Check that the mirrored headers of a request match its body, and return
/// the parameter headers of a tool call, which the endpoint checks against
/// the annotations of the tool.
fn check_headers(headers: &HeaderMap, request: &JSONRPCRequest) -> Result<ParamHeaders> {
    let method = request.request.method.as_str();
    let version = request
        .request
        .params
        .as_ref()
        .and_then(|params| params._meta.as_ref())
        .and_then(|meta| meta.protocol_version.as_ref())
        .map_or("", ProtocolVersion::as_str);
    check_mirrored(
        PROTOCOL_VERSION,
        single_header(headers, PROTOCOL_VERSION)?,
        version,
    )?;
    check_mirrored("Mcp-Method", single_header(headers, "Mcp-Method")?, method)?;
    if let Some(name) = mirrored_name(request) {
        let header = decoded_header(headers, "Mcp-Name")?;
        check_mirrored("Mcp-Name", header.as_deref(), &name)?;
    }
    if method == "tools/call" {
        param_headers(headers)
    } else {
        Ok(ParamHeaders::default())
    }
}

/// Return the decoded `Mcp-Param-*` headers of a request, keyed by the
/// lowercase name portion.
fn param_headers(headers: &HeaderMap) -> Result<ParamHeaders> {
    let prefix = MCP_PARAM_HEADER_PREFIX.to_ascii_lowercase();
    let mut params = ParamHeaders::default();
    for name in headers.keys() {
        if let Some(param) = name.as_str().strip_prefix(&prefix)
            && let Some(value) = decoded_header(headers, name.as_str())?
        {
            params.0.insert(param.to_owned(), value);
        }
    }
    Ok(params)
}

/// Return the HTTP status of a JSON response: errors of routing and
/// validation are `400`, and an unknown method is `404`.
fn status_of(response: &JSONRPCResponse) -> StatusCode {
    match response {
        JSONRPCResponse::Error(error) => match error.error.code {
            METHOD_NOT_FOUND => StatusCode::NOT_FOUND,
            HEADER_MISMATCH | MISSING_REQUIRED_CLIENT_CAPABILITY | UNSUPPORTED_PROTOCOL_VERSION => {
                StatusCode::BAD_REQUEST
            }
            _ => StatusCode::OK,
        },
        JSONRPCResponse::Result(_) => StatusCode::OK,
    }
}

/// Return a JSON response for a JSON-RPC response with `status`.
fn json(status: StatusCode, response: JSONRPCResponse) -> Response {
    (status, Json(JSONRPCMessage::Response(response))).into_response()
}

/// Return the SSE event of one JSON-RPC message.
fn event(message: &JSONRPCMessage) -> Event {
    Event::default().data(serde_json::to_string(message).expect("JSON-RPC messages encode"))
}

/// Return the SSE event of one notification.
fn notification_event(notification: &ServerNotification) -> Event {
    event(&notification_message(notification))
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{ServerCtx, ServerHandler, schema::ServerDescription};
    use tokio::time::{Instant, timeout};

    use super::*;

    /// A server that announces changes of its tool list, and never answers a
    /// custom request.
    struct Quiet;

    #[async_trait]
    impl ServerHandler for Quiet {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("quiet").with_tools_list_changed())
        }

        async fn custom_request(
            &self,
            _ctx: &ServerCtx,
            _method: &str,
            _params: Option<Value>,
        ) -> Result<Value> {
            pending().await
        }
    }

    /// Return a modern request for `method`.
    fn request(method: &str) -> JSONRPCRequest {
        let message = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": method,
            "params": {
                "notifications": {"toolsListChanged": true},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        }));
        match message.unwrap() {
            JSONRPCMessage::Request(request) => request,
            other => panic!("expected a request, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_request_gets_a_stream_after_the_grace_period() {
        let server = Server::new(|| Quiet);
        let requests =
            ModernRequests::new(&server, Duration::from_secs(15), CancellationToken::new());
        let request = request("test/quiet");
        let routed = requests.route(&request).unwrap();
        let (parts, ()) = http::Request::post("/")
            .header(PROTOCOL_VERSION, "2026-07-28")
            .header("Mcp-Method", "test/quiet")
            .body(())
            .unwrap()
            .into_parts();
        let started = Instant::now();
        let response = requests.post(parts, request, routed).await;
        assert_eq!(started.elapsed().as_secs(), RESPONSE_GRACE.as_secs());
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
    }

    #[tokio::test]
    async fn a_client_that_does_not_read_loses_its_subscription() {
        let endpoint = Endpoint::new(&Server::new(|| Quiet));
        let request = request(LISTEN);
        let context = endpoint.inner.route(&request).unwrap().unwrap();
        let (notifications_tx, mut notifications) = mpsc::channel(4);
        let mut serving = pin!(endpoint.serve(ModernRequest {
            request,
            context,
            principal: None,
            param_headers: ParamHeaders::default(),
            extensions: http::Extensions::new(),
            cancel: CancellationToken::new(),
            notifications: notifications_tx,
        }));
        select! {
            response = &mut serving => panic!("the subscription ended: {response:?}"),
            first = notifications.recv() => assert!(matches!(
                first,
                Some(ServerNotification::SubscriptionsAcknowledged { .. })
            )),
        }
        for _ in 0..5 {
            endpoint.notify(&ServerNotification::tool_list_changed());
        }
        let response = timeout(Duration::from_secs(5), serving).await;
        assert!(matches!(response, Ok(JSONRPCResponse::Error(_))));
    }
}
