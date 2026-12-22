//! The modern (2026-07-28) request path of the HTTP server: one POST for
//! each request, without a session.
//!
//! The server checks that the mirrored headers match the body, serves the
//! request on the shared endpoint, and answers with a JSON body, or with an
//! SSE stream when the request emits notifications before its response. A
//! `subscriptions/listen` request keeps its stream open. A client that closes
//! its POST cancels the request.

use std::{
    convert::Infallible, future::ready, result::Result as StdResult, sync::Arc, time::Duration,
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
use tmcp::{
    Error, RequestContext, RequestPrincipal, Result, Server,
    schema::{
        HEADER_MISMATCH, JSONRPCMessage, JSONRPCRequest, JSONRPCResponse, MCP_PARAM_HEADER_PREFIX,
        METHOD_NOT_FOUND, MISSING_REQUIRED_CLIENT_CAPABILITY, ProtocolVersion, ServerNotification,
        SupportedProtocolVersions, UNSUPPORTED_PROTOCOL_VERSION,
    },
    transport::{
        ModernEndpoint, ModernRequest, ParamHeaders, error_response, notification_message,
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
pub const RESPONSE_GRACE: Duration = Duration::from_secs(1);
/// How many notifications of one request wait for its stream.
const NOTIFICATION_BUFFER: usize = 256;

/// Serves the modern requests of a server.
#[derive(Clone)]
pub struct ModernRequests {
    /// The endpoint that serves every request.
    endpoint: Arc<ModernEndpoint>,
    /// How often a silent response stream sends a keep-alive.
    keep_alive: Duration,
}

impl ModernRequests {
    /// Serve the modern requests of `server`.
    pub fn new(server: &Server, keep_alive: Duration) -> Self {
        Self {
            endpoint: Arc::new(ModernEndpoint::new(server)),
            keep_alive,
        }
    }

    /// Route a request: `None` for a request without a protocol version in
    /// `_meta`, and else its context or the error that answers it.
    pub fn route(&self, request: &JSONRPCRequest) -> Option<Result<RequestContext>> {
        self.endpoint.route(request)
    }

    /// Send a server-wide notification to the open subscriptions.
    pub fn notify(&self, notification: &ServerNotification) {
        self.endpoint.notify(notification);
    }

    /// End the subscriptions with their results and the other requests after a
    /// grace period, and shut the handler down.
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
                return json(status, error_response(id, error));
            }
        };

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
        let mut response = async move {
            task.await.unwrap_or_else(|error| {
                let error = Error::InternalError(format!("the request failed: {error}"));
                error_response(id, error)
            })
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
        sse_response(stream, self.keep_alive)
    }
}

/// Return an SSE response with `events`, and a comment after each
/// `keep_alive` without one.
pub fn sse_response(
    events: impl Stream<Item = StdResult<Event, Infallible>> + Send + 'static,
    keep_alive: Duration,
) -> Response {
    (
        [(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        )],
        Sse::new(events).keep_alive(KeepAlive::new().interval(keep_alive)),
    )
        .into_response()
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
        error_response(request.id.clone(), error),
    )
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
pub fn event(message: &JSONRPCMessage) -> Event {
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
    use tokio::time::Instant;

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
        let requests = ModernRequests::new(&server, Duration::from_secs(15));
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
}
