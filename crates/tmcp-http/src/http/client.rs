//! HTTP client transport: streamable HTTP with SSE support.
//!
//! Outbound messages are sent as HTTP POSTs with bounded concurrency:
//! requests share a concurrency limit while notifications (notably
//! `notifications/cancelled`) bypass it, so a slow call can never block
//! cancellation. A persistent manager task keeps the standing SSE GET stream
//! connected with exponential backoff, reconnecting with `Last-Event-ID` so
//! the server can replay missed events.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use dashmap::DashMap;
use eventsource_stream::Eventsource;
use futures::{Sink, Stream, StreamExt, channel::mpsc};
use reqwest::Client as HttpClient;
use serde_json::{Map, Value};
use tmcp::{
    Error, Result,
    transport::{IncomingMessage, Transport, TransportStream},
};
use tokio::{
    sync::{Mutex, Notify, Semaphore, oneshot},
    task::{AbortHandle, JoinHandle},
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use super::{
    catalog::ToolCatalog,
    modern::{encode_header_value, mirrored_name},
};
use crate::{
    auth::{OAuth2Client, util::bearer_header},
    http::is_loopback_http_url,
    schema::{
        AUTHORIZATION_FAILED, ErrorObject, HEADER_MISMATCH, INTERNAL_ERROR, JSONRPC_VERSION,
        JSONRPCErrorResponse, JSONRPCMessage, JSONRPCNotification, JSONRPCRequest, JSONRPCResponse,
        ProtocolVersion, Request, RequestId, RequestParams,
    },
};

/// Idle read timeout between response chunks; SSE keep-alives reset it, so
/// long-lived streams survive while dead connections are detected.
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Timeout for establishing a TCP/TLS connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Initial delay between SSE reconnect attempts.
const SSE_RECONNECT_MIN: Duration = Duration::from_millis(250);

/// Maximum delay between SSE reconnect attempts.
const SSE_RECONNECT_MAX: Duration = Duration::from_secs(30);

/// Maximum concurrently in-flight outbound requests.
const MAX_CONCURRENT_REQUESTS: usize = 8;

/// HTTP client transport
pub struct HttpClientTransport {
    /// Endpoint URL for HTTP transport.
    endpoint: String,
    /// HTTP client used to send requests.
    client: HttpClient,
    /// Session identifier returned by the server.
    session_id: Arc<Mutex<Option<String>>>,
    /// Signalled when a session id is first captured.
    session_set: Arc<Notify>,
    /// Last observed SSE event id.
    last_event_id: Arc<Mutex<Option<String>>>,
    /// Headers attached to every HTTP request.
    static_headers: HeaderMap,
    /// Protocol version negotiated for the active session.
    protocol_version: Arc<Mutex<Option<ProtocolVersion>>>,
    /// Sender half for outbound JSON-RPC messages.
    sender: Option<mpsc::UnboundedSender<JSONRPCMessage>>,
    /// Receiver half for inbound JSON-RPC messages.
    receiver: Option<mpsc::UnboundedReceiver<JSONRPCMessage>>,
    /// Cancellation token stopping background tasks.
    shutdown: CancellationToken,
    /// OAuth client for attaching bearer tokens.
    oauth_client: Option<Arc<OAuth2Client>>,
}

/// Everything a background task needs to send messages and route replies.
#[derive(Clone)]
struct OutboundContext {
    /// HTTP client used to send requests.
    client: HttpClient,
    /// Endpoint URL for HTTP transport.
    endpoint: String,
    /// Session identifier returned by the server.
    session_id: Arc<Mutex<Option<String>>>,
    /// Signalled when a session id is first captured.
    session_set: Arc<Notify>,
    /// Last observed SSE event id.
    last_event_id: Arc<Mutex<Option<String>>>,
    /// Headers attached to every HTTP request.
    static_headers: HeaderMap,
    /// Protocol version negotiated for the active session.
    protocol_version: Arc<Mutex<Option<ProtocolVersion>>>,
    /// OAuth client for attaching bearer tokens.
    oauth_client: Option<Arc<OAuth2Client>>,
    /// Channel delivering inbound messages to the connection loop.
    sender: mpsc::UnboundedSender<JSONRPCMessage>,
    /// The POSTs of modern requests in flight. Closing one cancels its
    /// request on the server.
    inflight: Arc<DashMap<RequestId, AbortHandle>>,
    /// The header parameters of the listed tools.
    catalog: Arc<ToolCatalog>,
}

/// Stream wrapper for HTTP transport
struct HttpTransportStream {
    /// Sender for outgoing JSON-RPC messages.
    sender: mpsc::UnboundedSender<JSONRPCMessage>,
    /// Receiver for incoming JSON-RPC messages.
    receiver: mpsc::UnboundedReceiver<JSONRPCMessage>,
    /// Join handle for the outbound dispatch task.
    dispatch_task: JoinHandle<()>,
    /// Cancellation token stopping the SSE manager and in-flight sends.
    shutdown: CancellationToken,
}

impl Drop for HttpTransportStream {
    fn drop(&mut self) {
        self.dispatch_task.abort();
        self.shutdown.cancel();
    }
}

/// Capture a session id from response headers for initialize requests.
async fn update_session_id(is_initialize: bool, headers: &HeaderMap, ctx: &OutboundContext) {
    if !is_initialize {
        return;
    }

    let Some(sid) = headers.get("Mcp-Session-Id") else {
        return;
    };
    let Ok(sid_str) = sid.to_str() else {
        return;
    };

    let mut guard = ctx.session_id.lock().await;
    *guard = Some(sid_str.to_string());
    debug!("Got session ID: {}", sid_str);
    drop(guard);
    ctx.session_set.notify_one();
}

/// Return the protocol version in the `_meta` of a modern message.
fn modern_version(message: &JSONRPCMessage) -> Option<ProtocolVersion> {
    let JSONRPCMessage::Request(request) = message else {
        return None;
    };
    request
        .request
        .params
        .as_ref()?
        ._meta
        .as_ref()?
        .protocol_version
        .clone()
}

/// Return the request that a `notifications/cancelled` names.
fn cancelled_request(notification: &JSONRPCNotification) -> Option<RequestId> {
    if notification.notification.method != "notifications/cancelled" {
        return None;
    }
    let id = notification
        .notification
        .params
        .as_ref()?
        .other
        .get("requestId")?;
    serde_json::from_value(id.clone()).ok()
}

/// Return true if the message expects a JSON-RPC response body.
fn expects_response(msg: &JSONRPCMessage) -> bool {
    matches!(msg, JSONRPCMessage::Request(_))
}

/// Record the version from a successful initialize response.
async fn update_negotiated_protocol_version(
    request: &JSONRPCMessage,
    response: &JSONRPCMessage,
    ctx: &OutboundContext,
) {
    if !matches!(request, JSONRPCMessage::Request(request) if request.request.method == "initialize")
    {
        return;
    }
    let JSONRPCMessage::Response(JSONRPCResponse::Result(response)) = response else {
        return;
    };
    let Some(version) = response
        .result
        .other
        .get("protocolVersion")
        .and_then(|value| value.as_str())
        .and_then(|value| value.parse::<ProtocolVersion>().ok())
    else {
        return;
    };
    *ctx.protocol_version.lock().await = Some(version);
}

/// Return the initialized session's protocol-version header.
async fn protocol_version_header(ctx: &OutboundContext) -> Result<HeaderValue> {
    let version =
        ctx.protocol_version.lock().await.clone().ok_or_else(|| {
            Error::Protocol("HTTP session has no negotiated protocol version".into())
        })?;
    HeaderValue::from_str(version.as_str())
        .map_err(|_| Error::Protocol("invalid protocol version header".into()))
}

/// Read the requested version from an initialize request.
fn requested_protocol_version(message: &JSONRPCMessage) -> Option<ProtocolVersion> {
    let JSONRPCMessage::Request(request) = message else {
        return None;
    };
    if request.request.method != "initialize" {
        return None;
    }
    request
        .request
        .params
        .as_ref()?
        .other
        .get("protocolVersion")?
        .as_str()?
        .parse()
        .ok()
}

/// Parse a JSON-RPC response and forward it over the channel.
async fn forward_response(
    msg: &JSONRPCMessage,
    response: reqwest::Response,
    is_initialize: bool,
    ctx: &OutboundContext,
) {
    let headers = response.headers().clone();
    match response.json::<JSONRPCMessage>().await {
        Ok(response_msg) => {
            forward_parsed_response(msg, response_msg, is_initialize, &headers, ctx).await
        }
        Err(e) => {
            error!("Failed to parse response: {}", e);
            forward_request_error(
                msg,
                INTERNAL_ERROR,
                format!("Invalid response from server: {e}"),
                &ctx.sender,
            );
        }
    }
}

/// Update initialization state and forward one parsed HTTP response.
async fn forward_parsed_response(
    request: &JSONRPCMessage,
    response: JSONRPCMessage,
    is_initialize: bool,
    headers: &HeaderMap,
    ctx: &OutboundContext,
) {
    debug!("HTTP client received {}", response.summary());
    let mut response = response;
    ctx.catalog.observe(request, &mut response);
    update_negotiated_protocol_version(request, &response, ctx).await;
    update_session_id(is_initialize, headers, ctx).await;
    if let Err(error) = ctx.sender.unbounded_send(response) {
        error!("Failed to forward response: {}", error);
    }
}

/// Return true if a response is an SSE stream.
fn response_is_sse(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

/// Parse an SSE response stream and forward JSON-RPC messages.
///
/// If the stream ends without delivering a response to `msg`, a synthetic
/// error is forwarded so the request fails promptly instead of timing out.
async fn forward_sse_response(
    msg: &JSONRPCMessage,
    response: reqwest::Response,
    is_initialize: bool,
    ctx: &OutboundContext,
    last_event_id: &Arc<Mutex<Option<String>>>,
) {
    let mut saw_response = false;
    let headers = response.headers().clone();
    let stream = response.bytes_stream().eventsource();
    futures::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        match event {
            Ok(event) => {
                let event_id = event.id;
                if !event_id.is_empty() {
                    let mut guard = last_event_id.lock().await;
                    *guard = Some(event_id);
                }
                if let Ok(mut message) = serde_json::from_str::<JSONRPCMessage>(&event.data) {
                    saw_response |= matches!(message, JSONRPCMessage::Response(_));
                    ctx.catalog.observe(msg, &mut message);
                    update_negotiated_protocol_version(msg, &message, ctx).await;
                    update_session_id(is_initialize, &headers, ctx).await;
                    if ctx.sender.unbounded_send(message).is_err() {
                        return;
                    }
                }
            }
            Err(e) => {
                error!("SSE response error: {:?}", e);
                break;
            }
        }
    }
    if !saw_response {
        forward_request_error(
            msg,
            INTERNAL_ERROR,
            "Server closed the response stream without responding".to_string(),
            &ctx.sender,
        );
    }
}

/// Handle an HTTP response for a single outbound JSON-RPC message.
async fn handle_http_response(
    msg: &JSONRPCMessage,
    response: reqwest::Response,
    is_initialize: bool,
    ctx: &OutboundContext,
) {
    let status = response.status();
    if !status.is_success() {
        error!("HTTP request failed with status: {}", status);
        // A modern server explains a refused request with a JSON-RPC error in
        // the body, such as an unsupported protocol version: forward it.
        if status != StatusCode::UNAUTHORIZED
            && let Ok(message @ JSONRPCMessage::Response(JSONRPCResponse::Error(_))) =
                response.json::<JSONRPCMessage>().await
        {
            if ctx.sender.unbounded_send(message).is_err() {
                error!("Failed to forward the error response");
            }
            return;
        }
        forward_status_error(msg, status, &ctx.sender);
        return;
    }

    if !expects_response(msg) {
        return;
    }

    if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
        return;
    }

    if response_is_sse(&response) {
        forward_sse_response(msg, response, is_initialize, ctx, &ctx.last_event_id).await;
    } else {
        forward_response(msg, response, is_initialize, ctx).await;
    }
}

/// Forward an HTTP status failure to a waiting JSON-RPC request, if any.
fn forward_status_error(
    msg: &JSONRPCMessage,
    status: reqwest::StatusCode,
    sender: &mpsc::UnboundedSender<JSONRPCMessage>,
) {
    let code = if status == StatusCode::UNAUTHORIZED {
        AUTHORIZATION_FAILED
    } else {
        INTERNAL_ERROR
    };
    let message = if status == StatusCode::UNAUTHORIZED {
        "Authorization failed: HTTP 401 Unauthorized".to_string()
    } else {
        format!("HTTP request failed with status: {status}")
    };
    forward_request_error(msg, code, message, sender);
}

/// Forward a synthetic JSON-RPC error to a waiting request, if any.
fn forward_request_error(
    msg: &JSONRPCMessage,
    code: i32,
    message: String,
    sender: &mpsc::UnboundedSender<JSONRPCMessage>,
) {
    let JSONRPCMessage::Request(request) = msg else {
        return;
    };
    let response = JSONRPCMessage::Response(JSONRPCResponse::Error(JSONRPCErrorResponse {
        jsonrpc: JSONRPC_VERSION.to_string(),
        id: Some(request.id.clone()),
        error: ErrorObject {
            code,
            message,
            data: None,
        },
    }));
    if sender.unbounded_send(response).is_err() {
        error!("Failed to forward synthetic HTTP error response");
    }
}

impl HttpClientTransport {
    /// Create a new HTTP client transport for the provided endpoint.
    pub fn new(endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        // No total request timeout: SSE streams and long calls are bounded by
        // the idle read timeout instead, which keep-alives reset.
        let mut client = HttpClient::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT);
        if is_loopback_http_url(&endpoint) {
            client = client.no_proxy();
        }
        Self {
            endpoint,
            client: client.build().expect("Failed to create HTTP client"),
            session_id: Arc::new(Mutex::new(None)),
            session_set: Arc::new(Notify::new()),
            last_event_id: Arc::new(Mutex::new(None)),
            static_headers: HeaderMap::new(),
            protocol_version: Arc::new(Mutex::new(None)),
            sender: None,
            receiver: None,
            shutdown: CancellationToken::new(),
            oauth_client: None,
        }
    }

    /// Attach an OAuth client used to fetch bearer tokens for requests.
    pub fn with_oauth(mut self, oauth_client: Arc<OAuth2Client>) -> Self {
        self.oauth_client = Some(oauth_client);
        self
    }

    /// Attach static headers to every POST and SSE request.
    pub fn with_static_headers(mut self, headers: HeaderMap) -> Self {
        self.static_headers = sensitive_header_map(headers);
        self
    }
}

/// Outcome of an SSE connection attempt.
#[derive(Debug, Clone, Copy)]
enum SseOutcome {
    /// Session id not yet available.
    NoSession,
    /// Server does not support SSE at the endpoint.
    NotSupported,
    /// Stream ended or was cancelled.
    Closed,
}

/// Connect the standing SSE GET stream and forward events until it ends.
async fn connect_sse(ctx: &OutboundContext, shutdown: &CancellationToken) -> Result<SseOutcome> {
    let Some(session_id_value) = ctx.session_id.lock().await.clone() else {
        return Ok(SseOutcome::NoSession);
    };

    let mut headers = ctx.static_headers.clone();
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert("MCP-Protocol-Version", protocol_version_header(ctx).await?);
    headers.insert(
        "Mcp-Session-Id",
        HeaderValue::from_str(&session_id_value)
            .map_err(|_| Error::Transport("Invalid session ID".into()))?,
    );

    if let Some(last_event_id_value) = ctx.last_event_id.lock().await.clone() {
        headers.insert(
            "Last-Event-ID",
            HeaderValue::from_str(&last_event_id_value)
                .map_err(|_| Error::Transport("Invalid Last-Event-ID".into()))?,
        );
    }

    attach_bearer(ctx, &mut headers).await?;

    let response = ctx
        .client
        .get(&ctx.endpoint)
        .headers(headers)
        .send()
        .await
        .map_err(|e| Error::Transport(format!("Failed to connect SSE: {e}")))?;

    if response.status() == StatusCode::METHOD_NOT_ALLOWED {
        return Ok(SseOutcome::NotSupported);
    }

    if !response.status().is_success() {
        return Err(Error::Transport(format!(
            "SSE connection failed with status: {}",
            response.status()
        )));
    }

    let stream = response.bytes_stream().eventsource();
    futures::pin_mut!(stream);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            event = stream.next() => {
                match event {
                    Some(Ok(event)) => {
                        let event_id = event.id;
                        if !event_id.is_empty() {
                            let mut guard = ctx.last_event_id.lock().await;
                            *guard = Some(event_id);
                        }
                        if let Ok(msg) = serde_json::from_str::<JSONRPCMessage>(&event.data)
                            && ctx.sender.unbounded_send(msg).is_err()
                        {
                            break;
                        }
                    }
                    Some(Err(e)) => {
                        error!("SSE error: {:?}", e);
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    Ok(SseOutcome::Closed)
}

/// Keep the standing SSE stream connected with exponential backoff.
///
/// Waits for the session id to be captured, then reconnects whenever the
/// stream ends. The server replays missed events via `Last-Event-ID`.
async fn run_sse_manager(ctx: OutboundContext, shutdown: CancellationToken) {
    let mut backoff = SSE_RECONNECT_MIN;
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        if ctx.session_id.lock().await.is_none() {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = ctx.session_set.notified() => continue,
            }
        }

        let connected_at = Instant::now();
        match connect_sse(&ctx, &shutdown).await {
            Ok(SseOutcome::NotSupported) => {
                debug!("Server does not support the SSE endpoint");
                return;
            }
            Ok(_) | Err(_) => {
                if shutdown.is_cancelled() {
                    return;
                }
                // A stream that stayed up for a while resets the backoff.
                if connected_at.elapsed() >= SSE_RECONNECT_MAX {
                    backoff = SSE_RECONNECT_MIN;
                }
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(SSE_RECONNECT_MAX);
            }
        }
    }
}

/// Send one outbound message, retrying once after an OAuth refresh on 401.
async fn send_outbound(ctx: OutboundContext, msg: JSONRPCMessage) {
    debug!("HTTP client sending {}", msg.summary());

    let is_initialize =
        matches!(&msg, JSONRPCMessage::Request(req) if req.request.method == "initialize");

    let request = match outbound_post_request(&ctx, &msg).await {
        Ok(request) => request,
        Err(error) => {
            forward_prepare_error(&ctx, &msg, &error);
            return;
        }
    };

    let mut response_result = send_http_message(&ctx, request.headers, &msg).await;

    if matches!(&response_result, Ok(response) if response.status() == StatusCode::UNAUTHORIZED)
        && let Some(retried) = retry_unauthorized(&ctx, request.access_token.as_deref(), &msg).await
    {
        response_result = retried;
    }

    let response_result = match response_result {
        Ok(response)
            if response.status() == StatusCode::BAD_REQUEST && is_modern_tool_call(&msg) =>
        {
            match retry_header_mismatch(&ctx, &msg, response).await {
                Some(retried) => retried,
                None => return,
            }
        }
        other => other,
    };

    dispatch_response(&ctx, &msg, is_initialize, response_result).await;
}

/// The most `tools/list` pages that a catalog refresh reads.
const MAX_CATALOG_PAGES: usize = 64;

/// Return whether `msg` is a modern `tools/call`.
fn is_modern_tool_call(msg: &JSONRPCMessage) -> bool {
    matches!(msg, JSONRPCMessage::Request(request) if request.request.method == "tools/call")
        && modern_version(msg).is_some()
}

/// Recover a modern `tools/call` that the server refused with a header
/// mismatch: list the tools again, and send the call once more.
///
/// Returns the outcome of the retry, or `None` after forwarding a refusal
/// that the client cannot recover.
async fn retry_header_mismatch(
    ctx: &OutboundContext,
    msg: &JSONRPCMessage,
    response: reqwest::Response,
) -> Option<reqwest::Result<reqwest::Response>> {
    let status = response.status();
    let body = response.json::<JSONRPCMessage>().await;
    let mismatch = matches!(
        &body,
        Ok(JSONRPCMessage::Response(JSONRPCResponse::Error(error)))
            if error.error.code == HEADER_MISMATCH
    );
    if mismatch
        && refresh_catalog(ctx, msg).await
        && let Ok(request) = outbound_post_request(ctx, msg).await
    {
        return Some(send_http_message(ctx, request.headers, msg).await);
    }
    match body {
        Ok(message @ JSONRPCMessage::Response(JSONRPCResponse::Error(_))) => {
            if ctx.sender.unbounded_send(message).is_err() {
                error!("Failed to forward the error response");
            }
        }
        _ => forward_status_error(msg, status, &ctx.sender),
    }
    None
}

/// List the tools again into the catalog, with the protocol metadata of the
/// request `call`. Returns whether every page arrived.
async fn refresh_catalog(ctx: &OutboundContext, call: &JSONRPCMessage) -> bool {
    let JSONRPCMessage::Request(call) = call else {
        return false;
    };
    let mut meta = call
        .request
        .params
        .as_ref()
        .and_then(|params| params._meta.clone());
    if let Some(meta) = &mut meta {
        meta.progress_token = None;
    }
    let mut cursor = None;
    for page in 0..MAX_CATALOG_PAGES {
        let id = RequestId::String(format!("tmcp-tool-catalog-{page}"));
        let mut other = Map::new();
        if let Some(cursor) = cursor.take() {
            other.insert("cursor".to_owned(), cursor);
        }
        let list = JSONRPCMessage::Request(JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: id.clone(),
            request: Request {
                method: "tools/list".to_owned(),
                params: Some(RequestParams {
                    _meta: meta.clone(),
                    other,
                }),
            },
        });
        let Ok(request) = outbound_post_request(ctx, &list).await else {
            return false;
        };
        let Ok(response) = send_http_message(ctx, request.headers, &list).await else {
            return false;
        };
        let Some(mut result) = read_result(response, &id).await else {
            return false;
        };
        ctx.catalog.record(&mut result);
        match result.remove("nextCursor") {
            Some(next) if !next.is_null() => cursor = Some(next),
            _ => return true,
        }
    }
    true
}

/// Return the result of the request `id` from its HTTP response, as JSON or
/// in an SSE stream.
async fn read_result(response: reqwest::Response, id: &RequestId) -> Option<Map<String, Value>> {
    if !response.status().is_success() {
        return None;
    }
    let result_of = |message: JSONRPCMessage| match message {
        JSONRPCMessage::Response(JSONRPCResponse::Result(response)) if &response.id == id => {
            Some(Some(response.result.other))
        }
        JSONRPCMessage::Response(_) => Some(None),
        _ => None,
    };
    if !response_is_sse(&response) {
        return response
            .json::<JSONRPCMessage>()
            .await
            .ok()
            .and_then(result_of)?;
    }
    let stream = response.bytes_stream().eventsource();
    futures::pin_mut!(stream);
    while let Some(Ok(event)) = stream.next().await {
        if let Ok(message) = serde_json::from_str::<JSONRPCMessage>(&event.data)
            && let Some(result) = result_of(message)
        {
            return result;
        }
    }
    None
}

/// Route the HTTP outcome of one outbound message back to the connection.
async fn dispatch_response(
    ctx: &OutboundContext,
    msg: &JSONRPCMessage,
    is_initialize: bool,
    response_result: reqwest::Result<reqwest::Response>,
) {
    match response_result {
        Ok(response) => {
            debug!("HTTP response status: {}", response.status());
            handle_http_response(msg, response, is_initialize, ctx).await;
        }
        Err(e) => {
            error!("Failed to send HTTP request to {}: {:?}", ctx.endpoint, e);
            forward_request_error(
                msg,
                INTERNAL_ERROR,
                format!("HTTP request failed: {e}"),
                &ctx.sender,
            );
        }
    }
}

/// Report a header-preparation failure to the waiting request, if any.
fn forward_prepare_error(ctx: &OutboundContext, msg: &JSONRPCMessage, error: &Error) {
    error!("Failed to prepare HTTP request headers: {}", error);
    let code = if matches!(error, Error::AuthorizationFailed(_)) {
        AUTHORIZATION_FAILED
    } else {
        INTERNAL_ERROR
    };
    forward_request_error(msg, code, error.to_string(), &ctx.sender);
}

/// Refresh the OAuth token after a 401 and resend the message.
///
/// Returns None when no retry is possible (no OAuth configured, the token
/// already changed, or the refresh failed).
async fn retry_unauthorized(
    ctx: &OutboundContext,
    sent_token: Option<&str>,
    msg: &JSONRPCMessage,
) -> Option<reqwest::Result<reqwest::Response>> {
    let oauth = ctx.oauth_client.as_ref()?;
    let sent_token = sent_token?;

    if let Err(error) = oauth.refresh_access_token_if_current(sent_token).await {
        error!(
            "OAuth token refresh failed after HTTP 401; re-authentication required: {}",
            error
        );
        return None;
    }
    match outbound_post_request(ctx, msg).await {
        Ok(request) => Some(send_http_message(ctx, request.headers, msg).await),
        Err(error) => {
            error!("Failed to prepare retried HTTP request headers: {}", error);
            None
        }
    }
}

#[async_trait]
impl Transport for HttpClientTransport {
    async fn connect(&mut self) -> Result<()> {
        info!("Connecting to HTTP endpoint: {}", self.endpoint);

        // Create channels for bidirectional communication
        let (tx, rx) = mpsc::unbounded();
        self.sender = Some(tx);
        self.receiver = Some(rx);

        Ok(())
    }

    fn framed(mut self: Box<Self>) -> Result<Box<dyn TransportStream>> {
        let sender = self.sender.take().ok_or(Error::TransportDisconnected)?;
        let receiver = self.receiver.take().ok_or(Error::TransportDisconnected)?;

        let ctx = OutboundContext {
            client: self.client.clone(),
            endpoint: self.endpoint.clone(),
            session_id: self.session_id.clone(),
            session_set: self.session_set.clone(),
            last_event_id: self.last_event_id.clone(),
            static_headers: self.static_headers.clone(),
            protocol_version: self.protocol_version.clone(),
            oauth_client: self.oauth_client.clone(),
            sender,
            inflight: Arc::new(DashMap::new()),
            catalog: Arc::new(ToolCatalog::default()),
        };

        let shutdown = self.shutdown.clone();
        tokio::spawn(run_sse_manager(ctx.clone(), shutdown));

        let (http_tx, mut http_rx) = mpsc::unbounded::<JSONRPCMessage>();
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));

        let dispatch_task = tokio::spawn(async move {
            while let Some(msg) = http_rx.next().await {
                let task_ctx = ctx.clone();
                // Closing the POST of a modern request cancels it; the modern
                // era sends no cancellation notification over HTTP.
                if let JSONRPCMessage::Notification(notification) = &msg
                    && let Some(id) = cancelled_request(notification)
                    && let Some((_, post)) = ctx.inflight.remove(&id)
                {
                    post.abort();
                    continue;
                }
                if expects_response(&msg) {
                    let Ok(permit) = semaphore.clone().acquire_owned().await else {
                        break;
                    };
                    let modern_id = match &msg {
                        JSONRPCMessage::Request(request) if modern_version(&msg).is_some() => {
                            Some(request.id.clone())
                        }
                        _ => None,
                    };
                    let inflight = Arc::clone(&ctx.inflight);
                    let done_id = modern_id.clone();
                    // The task starts after its registration, so that its
                    // removal always comes after the insertion.
                    let (registered_tx, registered_rx) = oneshot::channel::<()>();
                    let post = tokio::spawn(async move {
                        let _permit = permit;
                        drop(registered_rx.await);
                        send_outbound(task_ctx, msg).await;
                        if let Some(id) = done_id {
                            inflight.remove(&id);
                        }
                    });
                    if let Some(id) = modern_id {
                        ctx.inflight.insert(id, post.abort_handle());
                    }
                    registered_tx.send(()).ok();
                } else {
                    // Notifications and responses bypass the request limit so
                    // cancellations are never stuck behind slow calls.
                    tokio::spawn(send_outbound(task_ctx, msg));
                }
            }
        });

        Ok(Box::new(HttpTransportStream {
            sender: http_tx,
            receiver,
            dispatch_task,
            shutdown: self.shutdown.clone(),
        }))
    }

    fn remote_addr(&self) -> String {
        self.endpoint.clone()
    }
}

/// HTTP POST request data for one outbound JSON-RPC message.
struct OutboundPostRequest {
    /// Headers attached to the request.
    headers: HeaderMap,
    /// Access token attached to the request, if OAuth is configured.
    access_token: Option<String>,
}

/// Builds HTTP POST request data for one outbound JSON-RPC message.
async fn outbound_post_request(
    ctx: &OutboundContext,
    message: &JSONRPCMessage,
) -> Result<OutboundPostRequest> {
    let mut headers = ctx.static_headers.clone();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    // A modern request mirrors its version, method, and name into headers,
    // and has no session.
    if let Some(version) = modern_version(message)
        && let JSONRPCMessage::Request(request) = message
    {
        let header_value = |value: &str| {
            HeaderValue::from_str(value)
                .map_err(|_| Error::Protocol(format!("invalid header value `{value}`")))
        };
        headers.insert("MCP-Protocol-Version", header_value(version.as_str())?);
        headers.insert("Mcp-Method", header_value(&request.request.method)?);
        if let Some(name) = mirrored_name(request) {
            headers.insert("Mcp-Name", header_value(&encode_header_value(&name))?);
        }
        for (name, value) in ctx.catalog.headers(request) {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| Error::Protocol(format!("invalid header name `{name}`")))?;
            headers.insert(name, header_value(&value)?);
        }
        let access_token = attach_bearer(ctx, &mut headers).await?;
        return Ok(OutboundPostRequest {
            headers,
            access_token,
        });
    }
    let version = match requested_protocol_version(message) {
        Some(version) => Some(version),
        None => ctx.protocol_version.lock().await.clone(),
    };
    if let Some(version) = version {
        headers.insert(
            "MCP-Protocol-Version",
            HeaderValue::from_str(version.as_str())
                .map_err(|_| Error::Protocol("invalid protocol version header".into()))?,
        );
    }

    if let Some(ref sid) = *ctx.session_id.lock().await {
        headers.insert(
            "Mcp-Session-Id",
            HeaderValue::from_str(sid)
                .map_err(|_| Error::Transport("Invalid session ID".into()))?,
        );
    }

    let access_token = attach_bearer(ctx, &mut headers).await?;

    Ok(OutboundPostRequest {
        headers,
        access_token,
    })
}

/// Attach a bearer token from the configured OAuth client, returning the token
/// used.
async fn attach_bearer(ctx: &OutboundContext, headers: &mut HeaderMap) -> Result<Option<String>> {
    let Some(oauth_client) = &ctx.oauth_client else {
        return Ok(None);
    };
    let token = oauth_client.get_valid_token().await?;
    headers.insert(header::AUTHORIZATION, bearer_header(&token)?);
    Ok(Some(token))
}

/// Marks caller-supplied static headers as sensitive before attaching them.
fn sensitive_header_map(mut headers: HeaderMap) -> HeaderMap {
    for value in headers.values_mut() {
        value.set_sensitive(true);
    }
    headers
}

/// Sends one outbound JSON-RPC message over HTTP.
async fn send_http_message(
    ctx: &OutboundContext,
    headers: HeaderMap,
    msg: &JSONRPCMessage,
) -> reqwest::Result<reqwest::Response> {
    ctx.client
        .post(&ctx.endpoint)
        .headers(headers)
        .json(msg)
        .send()
        .await
}

impl Stream for HttpTransportStream {
    type Item = Result<IncomingMessage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.receiver.poll_next_unpin(cx) {
            Poll::Ready(Some(message)) => Poll::Ready(Some(Ok(IncomingMessage {
                message,
                extensions: http::Extensions::new(),
            }))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Sink<JSONRPCMessage> for HttpTransportStream {
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: JSONRPCMessage) -> Result<()> {
        self.sender
            .unbounded_send(item)
            .map_err(|_| Error::ConnectionClosed)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl TransportStream for HttpTransportStream {}

#[cfg(test)]
mod tests {
    use futures::SinkExt;
    use tmcp::schema::{JSONRPCNotification, JSONRPCRequest, Notification, Request, RequestId};

    use super::*;

    #[tokio::test]
    async fn test_http_client_transport_creation() {
        let transport = HttpClientTransport::new("http://localhost:8080");
        assert_eq!(transport.endpoint, "http://localhost:8080");
    }

    #[test]
    fn transport_accepts_loopback_and_remote_http_endpoints() {
        for endpoint in [
            "http://localhost",
            "https://LOCALHOST/path",
            "http://127.99.1.2:8080/mcp",
            "https://[::1]/mcp",
            "https://example.com/mcp",
        ] {
            assert_eq!(HttpClientTransport::new(endpoint).endpoint, endpoint);
        }
    }

    #[test]
    fn test_http_client_transport_static_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Verber-Auth", HeaderValue::from_static("secret"));

        let transport =
            HttpClientTransport::new("http://localhost:8080").with_static_headers(headers);

        assert_eq!(
            transport.static_headers.get("X-Verber-Auth"),
            Some(&HeaderValue::from_static("secret"))
        );
    }

    #[test]
    fn test_http_client_transport_static_headers_are_debug_redacted() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Verber-Auth", HeaderValue::from_static("secret"));

        let transport =
            HttpClientTransport::new("http://localhost:8080").with_static_headers(headers);
        let debug = format!("{:?}", transport.static_headers);

        assert!(!debug.contains("secret"));
    }

    #[test]
    fn unauthorized_status_forwards_authorization_error_response() {
        let request = JSONRPCMessage::Request(JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: RequestId::String("request-1".to_string()),
            request: Request {
                method: "tools/call".to_string(),
                params: None,
            },
        });
        let (tx, mut rx) = mpsc::unbounded();

        forward_status_error(&request, StatusCode::UNAUTHORIZED, &tx);

        let response = rx.try_recv().unwrap();
        let JSONRPCMessage::Response(JSONRPCResponse::Error(error)) = response else {
            panic!("expected error response");
        };
        assert_eq!(error.error.code, AUTHORIZATION_FAILED);
        assert_eq!(error.id, Some(RequestId::String("request-1".to_string())));
        assert!(
            error
                .error
                .message
                .contains("Authorization failed: HTTP 401 Unauthorized")
        );
    }

    #[tokio::test]
    async fn test_http_transport_stream() {
        let (tx1, rx1) = mpsc::unbounded();
        let (tx2, rx2) = mpsc::unbounded();
        let shutdown1 = CancellationToken::new();
        let shutdown2 = CancellationToken::new();

        let mut stream1 = HttpTransportStream {
            sender: tx1,
            receiver: rx2,
            dispatch_task: tokio::spawn(async {}), // Dummy task for testing
            shutdown: shutdown1,
        };

        let mut stream2 = HttpTransportStream {
            sender: tx2,
            receiver: rx1,
            dispatch_task: tokio::spawn(async {}), // Dummy task for testing
            shutdown: shutdown2,
        };

        // Test sending a message from stream1 to stream2
        let msg = JSONRPCMessage::Notification(JSONRPCNotification {
            jsonrpc: "2.0".to_string(),
            notification: Notification {
                method: "test".to_string(),
                params: None,
            },
        });

        stream1.send(msg.clone()).await.unwrap();

        let received = stream2.next().await.unwrap().unwrap().message;
        match (msg, received) {
            (JSONRPCMessage::Notification(n1), JSONRPCMessage::Notification(n2)) => {
                assert_eq!(n1.notification.method, n2.notification.method);
            }
            _ => panic!("Message type mismatch"),
        }
    }
}
