//! The client half of the streamable HTTP transport.
//!
//! Each outbound message is one HTTP POST on its own task. The tasks of
//! requests share a concurrency limit, which excludes the open streams of
//! `subscriptions/listen`. The dispatch loop never waits for that limit, so
//! nothing can hold back a cancellation. The loop owns every task: dropping
//! the stream of the transport closes all POSTs, which cancels their requests
//! on a modern server.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use eventsource_stream::Eventsource;
use futures::{Sink, Stream, StreamExt, channel::mpsc};
use reqwest::{Client as HttpClient, Response, redirect::Policy};
use serde_json::{Map, Value};
use tmcp::{
    Error, Result,
    transport::{IncomingMessage, Transport, TransportStream},
};
use tokio::{
    sync::{Semaphore, oneshot},
    task::{AbortHandle, JoinHandle, JoinSet},
    time::timeout,
};
use tracing::{debug, info, warn};

use super::{
    catalog::ToolCatalog,
    headers::{cancelled_request, encode_header_value, mirrored_name},
    is_loopback_http_url,
    legacy::client::{LegacySession, SseCursor, run_event_stream},
};
use crate::{
    auth::{
        OAuth2Client,
        challenge::bearer_challenge,
        util::{bearer_header, require_https_or_loopback},
    },
    schema::{
        ErrorObject, HEADER_MISMATCH, INTERNAL_ERROR, JSONRPC_VERSION, JSONRPCErrorResponse,
        JSONRPCMessage, JSONRPCRequest, JSONRPCResponse, ProtocolVersion, Request, RequestId,
        RequestParams,
    },
};

/// Timeout for establishing a TCP/TLS connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a connection is silent before TCP probes the server.
const KEEPALIVE: Duration = Duration::from_secs(60);

/// The time between the probes of a silent connection.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// How many probes without an answer end a connection.
const KEEPALIVE_RETRIES: u32 = 4;

/// How long the end of the legacy handshake holds the messages after it.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the server can take to accept a message that expects no answer.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum concurrently in-flight outbound requests.
const MAX_CONCURRENT_REQUESTS: usize = 8;

/// The most `tools/list` pages that a catalog refresh reads.
const MAX_CATALOG_PAGES: usize = 64;

/// The HTTP transport of a client.
///
/// At most eight requests are in flight at a time, without the open
/// subscriptions. A further request waits, and the wait counts toward its
/// deadline. Eight calls that end only after a ninth one therefore block each
/// other.
pub struct HttpClientTransport {
    /// Endpoint URL for HTTP transport.
    endpoint: String,
    /// Headers attached to every HTTP request.
    static_headers: HeaderMap,
    /// A bearer token attached to every HTTP request.
    bearer: Option<String>,
    /// OAuth client for attaching bearer tokens.
    oauth_client: Option<Arc<OAuth2Client>>,
}

impl HttpClientTransport {
    /// Create a new HTTP client transport for the provided endpoint.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            static_headers: HeaderMap::new(),
            bearer: None,
            oauth_client: None,
        }
    }

    /// Attach an OAuth client used to fetch bearer tokens for requests. The
    /// endpoint must then use HTTPS, or be on a loopback host.
    ///
    /// While the client has no token, the requests go without one, and the
    /// [`Error::AuthorizationFailed`] has the challenge of the server.
    pub fn with_oauth(mut self, oauth_client: Arc<OAuth2Client>) -> Self {
        self.oauth_client = Some(oauth_client);
        self
    }

    /// Attach a bearer token to every HTTP request. The endpoint must then use
    /// HTTPS, or be on a loopback host. The connection fails when a header
    /// cannot carry the token.
    pub fn with_bearer(mut self, token: impl Into<String>) -> Self {
        self.bearer = Some(token.into());
        self
    }

    /// Attach static headers to every POST and SSE request.
    pub fn with_static_headers(mut self, mut headers: HeaderMap) -> Self {
        for value in headers.values_mut() {
            value.set_sensitive(true);
        }
        self.static_headers = headers;
        self
    }
}

#[async_trait]
impl Transport for HttpClientTransport {
    async fn connect(&mut self) -> Result<()> {
        if self.oauth_client.is_some() || self.bearer.is_some() {
            require_https_or_loopback(&self.endpoint, "MCP endpoint")?;
        }
        // The first POST opens the first connection.
        info!("Connecting to HTTP endpoint: {}", self.endpoint);
        Ok(())
    }

    fn framed(self: Box<Self>) -> Result<Box<dyn TransportStream>> {
        let (inbound_tx, inbound) = mpsc::unbounded();
        let (outbound, outbound_rx) = mpsc::unbounded();
        let connection = Connection::new(*self, inbound_tx)?;
        let dispatch = tokio::spawn(dispatch(Arc::new(connection), outbound_rx));
        Ok(Box::new(HttpTransportStream {
            outbound,
            inbound,
            dispatch,
        }))
    }

    fn remote_addr(&self) -> String {
        self.endpoint.clone()
    }
}

/// The message stream of one HTTP connection.
struct HttpTransportStream {
    /// The messages for the server.
    outbound: mpsc::UnboundedSender<JSONRPCMessage>,
    /// The messages from the server, and the local failures of requests.
    inbound: mpsc::UnboundedReceiver<IncomingMessage>,
    /// The dispatch loop, which owns every task of the connection.
    dispatch: JoinHandle<()>,
}

impl Drop for HttpTransportStream {
    fn drop(&mut self) {
        self.dispatch.abort();
    }
}

impl Stream for HttpTransportStream {
    type Item = Result<IncomingMessage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inbound.poll_next_unpin(cx).map(|next| next.map(Ok))
    }
}

impl Sink<JSONRPCMessage> for HttpTransportStream {
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: JSONRPCMessage) -> Result<()> {
        self.outbound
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

/// A request whose POST has not finished.
struct InFlight {
    /// Closes the POST.
    post: AbortHandle,
    /// Whether closing the POST is all that cancels the request: always in
    /// the modern era, and in the legacy era only before the POST starts.
    /// The server of a running legacy request needs a notification too.
    abort_cancels: Arc<AtomicBool>,
}

/// Send each outbound message on its own task, until the stream drops.
async fn dispatch(
    connection: Arc<Connection>,
    mut outbound: mpsc::UnboundedReceiver<JSONRPCMessage>,
) {
    let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut in_flight = HashMap::<RequestId, InFlight>::new();
    // Each task returns the request that it finished.
    let mut tasks = JoinSet::<Option<RequestId>>::new();
    let events = Arc::clone(&connection);
    tasks.spawn(async move {
        run_event_stream(&events).await;
        None
    });
    loop {
        let message = tokio::select! {
            message = outbound.next() => message,
            Some(finished) = tasks.join_next() => {
                if let Ok(Some(id)) = finished {
                    in_flight.remove(&id);
                }
                continue;
            }
        };
        let Some(message) = message else { return };
        let connection = Arc::clone(&connection);
        match &message {
            JSONRPCMessage::Request(request) => {
                let id = request.id.clone();
                let abort_cancels = Arc::new(AtomicBool::new(true));
                let task = send_request(
                    connection,
                    message,
                    Arc::clone(&slots),
                    Arc::clone(&abort_cancels),
                );
                let done = id.clone();
                let post = tasks.spawn(async move {
                    task.await;
                    Some(done)
                });
                in_flight.insert(
                    id,
                    InFlight {
                        post,
                        abort_cancels,
                    },
                );
                continue;
            }
            JSONRPCMessage::Notification(notification) => {
                // It ends the legacy handshake, and a server can refuse what
                // arrives before it. A server can also hold it until the client
                // answers a request, so the wait has a limit.
                if notification.notification.method == "notifications/initialized" {
                    let (sent, accepted) = oneshot::channel::<()>();
                    tasks.spawn(async move {
                        connection.send(&message).await;
                        drop(sent);
                        None
                    });
                    timeout(HANDSHAKE_TIMEOUT, accepted).await.ok();
                    continue;
                }
                if let Some(id) = cancelled_request(notification) {
                    if let Some(request) = in_flight.remove(&id) {
                        request.post.abort();
                        if request.abort_cancels.load(Ordering::Acquire) {
                            continue;
                        }
                    }
                    // Only a legacy server knows the notification.
                    if !connection.session.is_initialized() {
                        continue;
                    }
                }
            }
            JSONRPCMessage::Response(_) => {}
        }
        tasks.spawn(async move {
            connection.send(&message).await;
            None
        });
    }
}

/// Send one request once it has a slot. A subscription needs none, because
/// its stream stays open.
async fn send_request(
    connection: Arc<Connection>,
    message: JSONRPCMessage,
    slots: Arc<Semaphore>,
    abort_cancels: Arc<AtomicBool>,
) {
    let _slot = if is_listen(&message) {
        None
    } else {
        slots.acquire().await.ok()
    };
    abort_cancels.store(modern_version(&message).is_some(), Ordering::Release);
    connection.send(&message).await;
}

/// What the tasks of one connection share.
pub struct Connection {
    /// HTTP client used to send requests.
    pub client: HttpClient,
    /// Endpoint URL for HTTP transport.
    pub endpoint: String,
    /// Headers attached to every HTTP request.
    pub static_headers: HeaderMap,
    /// OAuth client for attaching bearer tokens.
    oauth_client: Option<Arc<OAuth2Client>>,
    /// The legacy session, empty on a modern connection.
    pub session: LegacySession,
    /// The header parameters of the listed tools.
    catalog: ToolCatalog,
    /// Channel delivering inbound messages to the connection loop.
    inbound: mpsc::UnboundedSender<IncomingMessage>,
}

impl Connection {
    /// Create the shared state of a connection.
    fn new(
        mut transport: HttpClientTransport,
        inbound: mpsc::UnboundedSender<IncomingMessage>,
    ) -> Result<Self> {
        if let Some(token) = &transport.bearer {
            let headers = &mut transport.static_headers;
            headers.insert(header::AUTHORIZATION, bearer_header(token)?);
        }
        // The deadline of a request bounds its wait, and the server can be
        // silent until then, so only TCP looks for a dead connection. A
        // redirect would carry the message and its headers to another place.
        let mut builder = HttpClient::builder()
            .redirect(Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_keepalive(KEEPALIVE)
            .tcp_keepalive_interval(KEEPALIVE_INTERVAL)
            .tcp_keepalive_retries(KEEPALIVE_RETRIES);
        if is_loopback_http_url(&transport.endpoint) {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|error| Error::Transport(format!("Failed to create HTTP client: {error}")))?;
        Ok(Self {
            client,
            endpoint: transport.endpoint,
            static_headers: transport.static_headers,
            oauth_client: transport.oauth_client,
            session: LegacySession::default(),
            catalog: ToolCatalog::default(),
            inbound,
        })
    }

    /// Deliver one message of the server.
    pub fn forward(&self, message: JSONRPCMessage) {
        debug!("HTTP client received {}", message.summary());
        self.deliver(IncomingMessage {
            message,
            extensions: http::Extensions::new(),
        });
    }

    /// Fail the request `message` with a local error. A message that expects
    /// no answer only logs it.
    fn fail(&self, message: &JSONRPCMessage, error: Error) {
        warn!("HTTP request to {} failed: {error}", self.endpoint);
        let JSONRPCMessage::Request(request) = message else {
            return;
        };
        let response = JSONRPCResponse::Error(JSONRPCErrorResponse {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(request.id.clone()),
            error: ErrorObject {
                code: INTERNAL_ERROR,
                message: error.to_string(),
                data: None,
            },
        });
        let mut extensions = http::Extensions::new();
        extensions.insert(error);
        self.deliver(IncomingMessage {
            message: JSONRPCMessage::Response(response),
            extensions,
        });
    }

    /// Hand a message to the connection loop.
    fn deliver(&self, message: IncomingMessage) {
        if self.inbound.unbounded_send(message).is_err() {
            debug!("The connection closed before a message arrived");
        }
    }

    /// Send one message, and deliver what answers it.
    async fn send(&self, message: &JSONRPCMessage) {
        debug!("HTTP client sending {}", message.summary());
        if let Err(error) = self.exchange(message).await {
            self.fail(message, error);
        }
    }

    /// Send one message, and deliver the messages of its response. An error
    /// is a local failure of the exchange.
    ///
    /// When the server refuses a modern `tools/call` for its headers, the
    /// client lists the tools again and sends the call once more.
    async fn exchange(&self, message: &JSONRPCMessage) -> Result<()> {
        let mut recovered = false;
        loop {
            let response = self.post(message).await?;
            if response.status().is_success() {
                return self.receive(message, response).await;
            }
            // The server no longer knows the session, and only a new
            // connection can open another one.
            if response.status() == StatusCode::NOT_FOUND
                && modern_version(message).is_none()
                && self.session.is_named()
            {
                info!("The server ended the session at {}", self.endpoint);
                self.inbound.close_channel();
                return Ok(());
            }
            let mut refusal = refusal(message, response).await?;
            if !recovered
                && refusal.error.code == HEADER_MISMATCH
                && is_modern_tool_call(message)
                && self.refresh_catalog(message).await
            {
                recovered = true;
                continue;
            }
            // The POST says which request the server refused, whatever ID the
            // body has.
            if let JSONRPCMessage::Request(request) = message {
                refusal.id = Some(request.id.clone());
                self.forward(JSONRPCMessage::Response(JSONRPCResponse::Error(refusal)));
            }
            return Ok(());
        }
    }

    /// Send one message, and once more with a new token after a 401.
    async fn post(&self, message: &JSONRPCMessage) -> Result<Response> {
        let (response, token) = self.post_once(message).await?;
        if response.status() == StatusCode::UNAUTHORIZED
            && let (Some(oauth), Some(token)) = (&self.oauth_client, token)
        {
            match oauth.refresh_access_token_if_current(&token).await {
                Ok(_) => return Ok(self.post_once(message).await?.0),
                Err(error) => warn!("The token refresh after an HTTP 401 failed: {error}"),
            }
        }
        Ok(response)
    }

    /// Send one message, and return the response and the token that it used.
    async fn post_once(&self, message: &JSONRPCMessage) -> Result<(Response, Option<String>)> {
        let mut headers = self.headers(message)?;
        let token = self.attach_bearer(&mut headers).await?;
        let mut post = self.client.post(&self.endpoint);
        if !matches!(message, JSONRPCMessage::Request(_)) {
            post = post.timeout(ACCEPT_TIMEOUT);
        }
        let response = post
            .headers(headers)
            .json(message)
            .send()
            .await
            .map_err(|error| Error::Transport(format!("HTTP request failed: {error}")))?;
        Ok((response, token))
    }

    /// Return the headers of a POST, without its authorization.
    fn headers(&self, message: &JSONRPCMessage) -> Result<HeaderMap> {
        let mut headers = self.static_headers.clone();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        // A modern request mirrors its version, method, and name into
        // headers, and has no session.
        if let Some(version) = modern_version(message)
            && let JSONRPCMessage::Request(request) = message
        {
            let mut mirrored = vec![
                ("MCP-Protocol-Version".to_owned(), version.to_string()),
                ("Mcp-Method".to_owned(), request.request.method.clone()),
            ];
            if let Some(name) = mirrored_name(request) {
                mirrored.push(("Mcp-Name".to_owned(), encode_header_value(&name)));
            }
            mirrored.extend(self.catalog.headers(request)?);
            for (name, value) in mirrored {
                let invalid = || Error::Protocol(format!("invalid {name} header `{value}`"));
                headers.insert(
                    HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?,
                    HeaderValue::from_str(&value).map_err(|_| invalid())?,
                );
            }
        } else {
            self.session.add_headers(message, &mut headers)?;
        }
        Ok(headers)
    }

    /// Attach the bearer token of the configured OAuth client, and return it.
    /// Without a token, the server says in its refusal what the client needs.
    pub async fn attach_bearer(&self, headers: &mut HeaderMap) -> Result<Option<String>> {
        let Some(oauth_client) = &self.oauth_client else {
            return Ok(None);
        };
        let Some(token) = oauth_client.valid_token().await? else {
            return Ok(None);
        };
        headers.insert(header::AUTHORIZATION, bearer_header(&token)?);
        Ok(Some(token))
    }

    /// Deliver the messages of a successful response to `message`. A legacy
    /// stream that ends before its response goes on with a GET.
    async fn receive(&self, message: &JSONRPCMessage, mut response: Response) -> Result<()> {
        let JSONRPCMessage::Request(request) = message else {
            return Ok(());
        };
        let unanswered =
            || Error::Protocol("The HTTP response does not answer the request".to_owned());
        if matches!(
            response.status(),
            StatusCode::ACCEPTED | StatusCode::NO_CONTENT
        ) {
            return Err(unanswered());
        }
        let headers = response.headers().clone();
        let accept = |mut received: JSONRPCMessage| {
            let answered = match &mut received {
                JSONRPCMessage::Response(JSONRPCResponse::Error(error)) => {
                    // An error without an ID answers the request of its POST.
                    *error.id.get_or_insert_with(|| request.id.clone()) == request.id
                }
                JSONRPCMessage::Response(JSONRPCResponse::Result(result)) => {
                    result.id == request.id
                }
                _ => false,
            };
            self.catalog.observe(message, &mut received);
            self.session.observe(message, &received, &headers);
            self.forward(received);
            answered
        };
        if !is_event_stream(&response) {
            let received = response.json().await.map_err(|error: reqwest::Error| {
                let message = format!("Invalid response from server: {error}");
                if error.is_decode() {
                    Error::Protocol(message)
                } else {
                    Error::Transport(message)
                }
            })?;
            return if accept(received) {
                Ok(())
            } else {
                Err(unanswered())
            };
        }
        let mut answered = false;
        let mut cursor = SseCursor::default();
        loop {
            // Nothing follows the response, but the server may not end the
            // stream.
            let take = |received| {
                answered |= accept(received);
                answered
            };
            let lost = match cursor.read(response, take).await {
                _ if answered => return Ok(()),
                Ok(()) => Error::Transport(
                    "The server closed the response stream without a response".to_owned(),
                ),
                Err(error) => error,
            };
            if modern_version(message).is_some() {
                return Err(lost);
            }
            response = cursor.resume(self, lost).await?;
        }
    }

    /// List the tools again into the catalog, with the protocol metadata of
    /// the request `call`. Returns whether every page arrived.
    async fn refresh_catalog(&self, call: &JSONRPCMessage) -> bool {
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
            let Ok(response) = self.post(&list).await else {
                return false;
            };
            let Some(mut result) = read_result(response, &id).await else {
                return false;
            };
            self.catalog.record(&mut result);
            match result.remove("nextCursor") {
                Some(next) if !next.is_null() => cursor = Some(next),
                _ => return true,
            }
        }
        true
    }
}

/// Return the protocol version in the `_meta` of a modern request.
fn modern_version(message: &JSONRPCMessage) -> Option<&ProtocolVersion> {
    let JSONRPCMessage::Request(request) = message else {
        return None;
    };
    let params = request.request.params.as_ref()?;
    params._meta.as_ref()?.protocol_version.as_ref()
}

/// Return whether `message` opens a subscription.
fn is_listen(message: &JSONRPCMessage) -> bool {
    matches!(message, JSONRPCMessage::Request(request)
        if request.request.method == "subscriptions/listen")
}

/// Return whether `message` is a modern `tools/call`.
fn is_modern_tool_call(message: &JSONRPCMessage) -> bool {
    matches!(message, JSONRPCMessage::Request(request) if request.request.method == "tools/call")
        && modern_version(message).is_some()
}

/// Return true if a response is an SSE stream.
fn is_event_stream(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

/// Return the JSON-RPC error with which the server refused the POST of
/// `message`.
///
/// A refusal that asks for authorization, or that has no such body, is a
/// local error.
async fn refusal(message: &JSONRPCMessage, response: Response) -> Result<JSONRPCErrorResponse> {
    let status = response.status();
    let challenge = bearer_challenge(response.headers());
    if status == StatusCode::UNAUTHORIZED
        || (status == StatusCode::FORBIDDEN && challenge.is_some())
    {
        return Err(Error::AuthorizationFailed {
            message: format!("HTTP {status}"),
            challenge: challenge.map(Box::new),
        });
    }
    match response.json().await {
        Ok(JSONRPCMessage::Response(JSONRPCResponse::Error(error))) => Ok(error),
        _ => {
            let failure = format!("HTTP request failed with status: {status}");
            // A legacy server can refuse the probe of a modern client in this
            // way. Any other failure says nothing about the server.
            let refuses_probe = status.is_client_error()
                && !matches!(
                    status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                )
                && matches!(message, JSONRPCMessage::Request(request)
                    if request.request.method == "server/discover");
            Err(if refuses_probe {
                Error::Protocol(failure)
            } else {
                Error::Transport(failure)
            })
        }
    }
}

/// Return the result of the request `id` from its HTTP response, as JSON or
/// in an SSE stream.
async fn read_result(response: Response, id: &RequestId) -> Option<Map<String, Value>> {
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
    if !is_event_stream(&response) {
        return response.json().await.ok().and_then(result_of)?;
    }
    let mut events = Box::pin(response.bytes_stream().eventsource());
    while let Some(Ok(event)) = events.next().await {
        if let Ok(message) = serde_json::from_str(&event.data)
            && let Some(result) = result_of(message)
        {
            return result;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use futures::SinkExt;
    use tmcp::schema::{JSONRPCNotification, Notification};

    use super::*;

    #[test]
    fn transport_accepts_loopback_and_remote_http_endpoints() {
        for endpoint in [
            "http://localhost",
            "https://LOCALHOST/path",
            "http://127.99.1.2:8080/mcp",
            "https://[::1]/mcp",
            "https://example.com/mcp",
        ] {
            let transport = HttpClientTransport::new(endpoint);
            assert_eq!(transport.remote_addr(), endpoint);
        }
    }

    #[test]
    fn static_headers_are_redacted_in_debug_output() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Team-Auth", HeaderValue::from_static("secret"));

        let transport =
            HttpClientTransport::new("http://localhost:8080").with_static_headers(headers);

        assert_eq!(
            transport.static_headers.get("X-Team-Auth"),
            Some(&HeaderValue::from_static("secret"))
        );
        assert!(!format!("{:?}", transport.static_headers).contains("secret"));
    }

    #[tokio::test]
    async fn the_stream_carries_messages_both_ways() {
        let (outbound, mut sent) = mpsc::unbounded();
        let (received, inbound) = mpsc::unbounded();
        let mut stream = HttpTransportStream {
            outbound,
            inbound,
            dispatch: tokio::spawn(async {}),
        };
        let message = JSONRPCMessage::Notification(JSONRPCNotification {
            jsonrpc: "2.0".to_string(),
            notification: Notification {
                method: "test".to_string(),
                params: None,
            },
        });

        stream.send(message).await.unwrap();
        let message = sent.next().await.unwrap();
        assert!(
            matches!(&message, JSONRPCMessage::Notification(n) if n.notification.method == "test")
        );

        received
            .unbounded_send(IncomingMessage {
                message,
                extensions: http::Extensions::new(),
            })
            .unwrap();
        let received = stream.next().await.unwrap().unwrap().message;
        assert!(
            matches!(received, JSONRPCMessage::Notification(n) if n.notification.method == "test")
        );
    }
}
