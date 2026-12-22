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
use futures::{FutureExt as _, Stream};
use tmcp::{
    Error, RequestContext, RequestPrincipal,
    schema::{
        HEADER_MISMATCH, JSONRPCMessage, JSONRPCRequest, JSONRPCResponse, MCP_PARAM_HEADER_PREFIX,
        METHOD_NOT_FOUND, MISSING_REQUIRED_CLIENT_CAPABILITY, ProtocolVersion, ServerNotification,
        UNSUPPORTED_PROTOCOL_VERSION,
    },
    transport::{
        ModernEndpoint, ModernRequest, ParamHeaders, error_response, notification_message,
    },
};
use tokio::{sync::mpsc, task::yield_now};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::headers::{decode_header_value, mirrored_name};

/// How many scheduler turns a request gets to answer before its response
/// becomes a stream. A stream lets the server notice a client that closes it,
/// at the next keep-alive; a request that waits for headers cannot.
const PROMPT_TURNS: usize = 4;
/// How many notifications of one request wait for its stream.
const NOTIFICATION_BUFFER: usize = 64;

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

/// The future that serves one request.
type Serving = Pin<Box<dyn Future<Output = JSONRPCResponse> + Send>>;

/// Serve one modern request POST.
pub async fn serve(
    endpoint: Arc<ModernEndpoint>,
    headers: &HeaderMap,
    request: JSONRPCRequest,
    routed: Result<RequestContext, Error>,
    extensions: http::Extensions,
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
            return json(status, error_response(id, error));
        }
    };
    let param_headers = match param_headers(headers) {
        Ok(param_headers) => param_headers,
        Err(error) => return json(StatusCode::BAD_REQUEST, error_response(id, error)),
    };
    let (notification_tx, mut notification_rx) = mpsc::channel(NOTIFICATION_BUFFER);
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();
    let request = ModernRequest {
        request,
        context: request_context,
        principal: principal.map(RequestPrincipal),
        param_headers,
        extensions,
        cancel,
        notifications: notification_tx,
    };
    // The request runs on its own task, as on a stream transport, so that a
    // closed stream cancels it and the handler can finish its cleanup.
    let task = tokio::spawn(async move { endpoint.serve(request).await });
    let mut serving: Serving = Box::pin(async move {
        task.await.unwrap_or_else(|error| {
            error_response(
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
            first.push(notification_event(&notification));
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

    let stream = sse_stream(first, response, serving, notification_rx, guard);
    let mut sse = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(keep_alive))
        .into_response();
    sse.headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    sse
}

/// Return the SSE stream of a request: its first events, its later
/// notifications, and its response, which ends it.
///
/// Dropping the stream, when the client closes it, drops `guard`, which
/// cancels the request.
fn sse_stream(
    first: Vec<Event>,
    response: Option<JSONRPCResponse>,
    mut serving: Serving,
    mut notification_rx: mpsc::Receiver<ServerNotification>,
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
                    yield Ok(notification_event(&notification));
                }
                response = &mut serving => {
                    while let Ok(notification) = notification_rx.try_recv() {
                        yield Ok(notification_event(&notification));
                    }
                    yield Ok(event(&JSONRPCMessage::Response(response)));
                    return;
                }
            }
        }
    }
}
