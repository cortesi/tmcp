//! The modern (2026-07-28) request path of the HTTP server: one POST for
//! each request, without a session.
//!
//! The server checks that the mirrored headers match the body, serves the
//! request on the shared endpoint, and answers with a JSON body, or with an
//! SSE stream when the request emits notifications before its response. A
//! `subscriptions/listen` request keeps its stream open. Closing the stream
//! cancels the request.

use std::{convert::Infallible, pin::Pin, sync::Arc, time::Duration};

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::{FutureExt as _, Stream};
use tmcp::{
    Error, ModernEndpoint, ParamHeaders, RequestContext, RequestPrincipal, SubscriptionSink,
    error_response, notification_message,
    schema::{
        Era, HEADER_MISMATCH, JSONRPCMessage, JSONRPCRequest, JSONRPCResponse,
        MCP_PARAM_HEADER_PREFIX, METHOD_NOT_FOUND, MISSING_REQUIRED_CLIENT_CAPABILITY,
        ProtocolVersion, ServerNotification, UNSUPPORTED_PROTOCOL_VERSION,
    },
};
use tokio::{sync::mpsc, task::yield_now};
use tokio_util::sync::{CancellationToken, DropGuard};

/// The prefix of a Base64-encoded header value.
const SENTINEL_PREFIX: &str = "=?base64?";
/// The suffix of a Base64-encoded header value.
const SENTINEL_SUFFIX: &str = "?=";
/// How many scheduler turns a request gets to answer before its response
/// becomes a stream. A stream lets the server notice a client that closes it,
/// at the next keep-alive; a request that waits for headers cannot.
const PROMPT_TURNS: usize = 4;
/// How many notifications of one request wait for its stream.
const NOTIFICATION_BUFFER: usize = 64;

/// Encode a header value: as it is when it is safe plain ASCII, and else in
/// the Base64 sentinel form.
pub fn encode_header_value(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .bytes()
            .all(|byte| matches!(byte, 0x20..=0x7e | b'\t'))
        && !value.starts_with([' ', '\t'])
        && !value.ends_with([' ', '\t'])
        && !(value.starts_with(SENTINEL_PREFIX) && value.ends_with(SENTINEL_SUFFIX));
    if safe {
        value.to_owned()
    } else {
        format!(
            "{SENTINEL_PREFIX}{}{SENTINEL_SUFFIX}",
            STANDARD.encode(value)
        )
    }
}

/// Decode a header value in plain or Base64 sentinel form.
pub fn decode_header_value(value: &str) -> Option<String> {
    match value
        .strip_prefix(SENTINEL_PREFIX)
        .and_then(|rest| rest.strip_suffix(SENTINEL_SUFFIX))
    {
        Some(encoded) => STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        None => Some(value.to_owned()),
    }
}

/// Return the body value that the `Mcp-Name` header mirrors for a request.
pub fn mirrored_name(request: &JSONRPCRequest) -> Option<String> {
    let field = match request.request.method.as_str() {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "taskId",
        _ => return None,
    };
    request
        .request
        .params
        .as_ref()?
        .other
        .get(field)?
        .as_str()
        .map(str::to_owned)
}

/// Check that the mirrored headers of a modern request match its body.
fn check_headers(headers: &HeaderMap, request: &JSONRPCRequest) -> Result<(), Error> {
    let version = request
        .request
        .params
        .as_ref()
        .and_then(|params| params._meta.as_ref())
        .and_then(|meta| meta.protocol_version.as_ref())
        .map_or("", ProtocolVersion::as_str);
    let header = |name: &str| -> Result<Option<String>, Error> {
        headers
            .get(name)
            .map(|value| {
                value
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|_| Error::HeaderMismatch(format!("{name} is not valid ASCII")))
            })
            .transpose()
    };
    match header("MCP-Protocol-Version")? {
        None => {
            return Err(Error::HeaderMismatch(
                "the MCP-Protocol-Version header is missing".to_owned(),
            ));
        }
        Some(value) if value != version => {
            return Err(Error::HeaderMismatch(format!(
                "MCP-Protocol-Version header value '{value}' does not match body value '{version}'"
            )));
        }
        Some(_) => {}
    }
    match header("Mcp-Method")? {
        None => {
            return Err(Error::HeaderMismatch(
                "the Mcp-Method header is missing".to_owned(),
            ));
        }
        Some(value) if value != request.request.method => {
            return Err(Error::HeaderMismatch(format!(
                "Mcp-Method header value '{value}' does not match body value '{}'",
                request.request.method
            )));
        }
        Some(_) => {}
    }
    if let Some(expected) = mirrored_name(request) {
        let Some(value) = header("Mcp-Name")? else {
            return Err(Error::HeaderMismatch(
                "the Mcp-Name header is missing".to_owned(),
            ));
        };
        let decoded = decode_header_value(&value).ok_or_else(|| {
            Error::HeaderMismatch("the Mcp-Name header is not valid Base64".to_owned())
        })?;
        if decoded != expected {
            return Err(Error::HeaderMismatch(format!(
                "Mcp-Name header value '{decoded}' does not match body value '{expected}'"
            )));
        }
    }
    Ok(())
}

/// Return the decoded `Mcp-Param-*` headers of a request, keyed by the
/// lowercase name portion. A value with characters that a header may not
/// carry, or a sentinel that is not valid Base64, is a mismatch.
fn param_headers(headers: &HeaderMap) -> Result<ParamHeaders, Error> {
    let prefix = MCP_PARAM_HEADER_PREFIX.to_ascii_lowercase();
    let mut params = ParamHeaders::default();
    for (name, value) in headers {
        let Some(param) = name.as_str().strip_prefix(&prefix) else {
            continue;
        };
        // `to_str` admits only visible ASCII, space, and tab.
        let text = value.to_str().map_err(|_| {
            Error::HeaderMismatch(format!("the {name} header has invalid characters"))
        })?;
        let decoded = decode_header_value(text).ok_or_else(|| {
            Error::HeaderMismatch(format!("the {name} header is not valid Base64"))
        })?;
        params.0.insert(param.to_owned(), decoded);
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

/// Turn one notification of a request into the events of its own stream.
///
/// A change notification goes to the subscriptions that asked for it, not to
/// the stream of the request that emitted it. An acknowledgment opens its
/// subscription and goes to its own stream.
fn forward(endpoint: &ModernEndpoint, notification: &ServerNotification) -> Vec<Event> {
    if matches!(
        notification,
        ServerNotification::ToolListChanged { .. }
            | ServerNotification::PromptListChanged { .. }
            | ServerNotification::ResourceListChanged { .. }
            | ServerNotification::ResourceUpdated { .. }
    ) {
        endpoint.route_notification(notification);
        return Vec::new();
    }
    if matches!(
        notification,
        ServerNotification::SubscriptionsAcknowledged { .. }
    ) {
        return endpoint
            .route_notification(notification)
            .iter()
            .map(notification_event)
            .collect();
    }
    vec![notification_event(notification)]
}

/// The future that serves one request.
type Serving = Pin<Box<dyn Future<Output = JSONRPCResponse> + Send>>;

/// Serve one modern request POST.
pub async fn serve(
    endpoint: Arc<ModernEndpoint>,
    headers: &HeaderMap,
    request: JSONRPCRequest,
    routed: Result<RequestContext, Error>,
    mut extensions: http::Extensions,
    principal: Option<String>,
    keep_alive: Duration,
) -> Response {
    let id = request.id.clone();
    let routed = check_headers(headers, &request).and(routed);
    let request_context = match routed {
        Ok(request_context) => request_context,
        Err(error) => {
            let status = match error {
                Error::MethodNotFound(_) => StatusCode::NOT_FOUND,
                _ => StatusCode::BAD_REQUEST,
            };
            return json(status, error_response(Era::Modern, id, error));
        }
    };
    match param_headers(headers) {
        // The endpoint checks the parameter headers of a tool call against
        // the tool's annotations.
        Ok(params) if request.request.method == "tools/call" => {
            extensions.insert(params);
        }
        Ok(_) => {}
        Err(error) => {
            return json(
                StatusCode::BAD_REQUEST,
                error_response(Era::Modern, id, error),
            );
        }
    }
    if let Some(principal) = principal {
        extensions.insert(RequestPrincipal(principal));
    }
    let (subscription_tx, subscription_rx) = mpsc::unbounded_channel();
    let listens = request.request.method == "subscriptions/listen";
    if listens {
        extensions.insert(SubscriptionSink(subscription_tx));
    }
    let (notification_tx, mut notification_rx) = mpsc::channel(NOTIFICATION_BUFFER);
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();
    // The request runs on its own task, as on a stream transport, so that a
    // closed stream cancels it and the handler can finish its cleanup.
    let serving_endpoint = Arc::clone(&endpoint);
    let task = tokio::spawn(async move {
        serving_endpoint
            .serve(
                request,
                request_context,
                extensions,
                cancel,
                notification_tx,
            )
            .await
    });
    let mut serving: Serving = Box::pin(async move {
        task.await.unwrap_or_else(|error| {
            error_response(
                Era::Modern,
                id,
                Error::InternalError(format!("the request failed: {error}")),
            )
        })
    });

    // Answer with JSON when the response comes promptly, before any
    // notification of the request's own stream, and else with an SSE stream.
    let mut first = Vec::new();
    let mut response = None;
    for turn in 0..=PROMPT_TURNS {
        if let Some(ready) = (&mut serving).now_or_never() {
            response = Some(ready);
        }
        while let Ok(notification) = notification_rx.try_recv() {
            first.extend(forward(&endpoint, &notification));
        }
        if response.is_some() || !first.is_empty() || turn == PROMPT_TURNS {
            break;
        }
        yield_now().await;
    }
    if let Some(response) = &response
        && first.is_empty()
    {
        drop(guard);
        return json(status_of(response), response.clone());
    }

    let stream = sse_stream(
        endpoint,
        first,
        response,
        serving,
        notification_rx,
        subscription_rx,
        guard,
    );
    let mut sse = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(keep_alive))
        .into_response();
    sse.headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    sse
}

/// Return the SSE stream of a request: its first events, its later
/// notifications and subscription copies, and its response, which ends it.
///
/// Dropping the stream, when the client closes it, drops `guard`, which
/// cancels the request.
fn sse_stream(
    endpoint: Arc<ModernEndpoint>,
    first: Vec<Event>,
    response: Option<JSONRPCResponse>,
    mut serving: Serving,
    mut notification_rx: mpsc::Receiver<ServerNotification>,
    mut subscription_rx: mpsc::UnboundedReceiver<ServerNotification>,
    guard: DropGuard,
) -> impl Stream<Item = Result<Event, Infallible>> {
    async_stream::stream! {
        let _guard = guard;
        for event in first {
            yield Ok(event);
        }
        if let Some(response) = response {
            yield Ok(event(&JSONRPCMessage::Response(response)));
            return;
        }
        loop {
            tokio::select! {
                biased;
                Some(notification) = notification_rx.recv() => {
                    for event in forward(&endpoint, &notification) {
                        yield Ok(event);
                    }
                }
                Some(notification) = subscription_rx.recv() => {
                    yield Ok(notification_event(&notification));
                }
                response = &mut serving => {
                    while let Ok(notification) = notification_rx.try_recv() {
                        for event in forward(&endpoint, &notification) {
                            yield Ok(event);
                        }
                    }
                    yield Ok(event(&JSONRPCMessage::Response(response)));
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_encode_when_unsafe() {
        assert_eq!(encode_header_value("us-west1"), "us-west1");
        assert_eq!(
            encode_header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(encode_header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(
            encode_header_value("line1\nline2"),
            "=?base64?bGluZTEKbGluZTI=?="
        );
        assert_eq!(
            encode_header_value("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
        for value in ["us-west1", "Hello, 世界", " padded ", "=?base64?literal?="] {
            assert_eq!(
                decode_header_value(&encode_header_value(value)).as_deref(),
                Some(value)
            );
        }
    }
}
