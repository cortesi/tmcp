//! The sessions of the legacy era: one MCP connection for each session.
//!
//! An `initialize` POST opens a session. The session has its own handler and
//! its own connection loop, so its state is isolated from other clients:
//! - A POSTed request waits for its JSON-RPC response, which answers the POST
//!   as `application/json`.
//! - The notifications and requests of the server go to the standing GET SSE
//!   stream when one is open. The session retains recent events, and replays
//!   them after the `Last-Event-ID` of a client that reconnects.
//! - A POSTed notification or response goes to the connection loop, and gets
//!   `202 Accepted`.
//! - A DELETE ends the session.

use std::{
    collections::VecDeque,
    pin::Pin,
    result::Result as StdResult,
    sync::{self, Arc},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use axum::{
    Json,
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use dashmap::DashMap;
use futures::{Sink, SinkExt, Stream, StreamExt, channel::mpsc, future::join_all};
use tmcp::{
    Error, Result, Server, ServerHandle,
    schema::{
        JSONRPCMessage, JSONRPCRequest, JSONRPCResponse, ProtocolVersion, RequestId,
        ServerNotification,
    },
    transport::{IncomingMessage, Transport, TransportStream},
};
use tokio::{sync::oneshot, time::interval};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};
use uuid::Uuid;

use crate::{
    auth::server::AuthInfo,
    http::headers::{PROTOCOL_VERSION, SESSION_ID, cancelled_request},
};

/// Session inactivity timeout (1 hour).
const SESSION_TIMEOUT: Duration = Duration::from_secs(3600);

/// How often the server looks for inactive sessions.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum number of concurrent sessions before initialize is refused.
const MAX_SESSIONS: usize = 1024;

/// Messages queued towards a session's connection loop before POSTs wait.
const SESSION_INCOMING_BUFFER: usize = 64;

/// Events retained per session for `Last-Event-ID` replay.
const SSE_REPLAY_CAPACITY: usize = 256;

/// Events queued on a live SSE stream before it is considered stalled and
/// dropped; the client reconnects and resumes via replay.
const SSE_STREAM_CAPACITY: usize = 1024;

/// Extract the authenticated subject recorded by the auth middleware, if any.
fn auth_subject(extensions: &http::Extensions) -> Option<String> {
    extensions
        .get::<AuthInfo>()
        .map(|info| info.subject.clone())
}

/// The sessions of one server.
#[derive(Clone)]
pub struct LegacySessions {
    /// The open sessions, keyed by their server-generated ID.
    sessions: Arc<DashMap<String, OpenSession>>,
    /// The configured server, cloned for each session.
    server: Server,
    /// Fires when the server stops: it then opens no session.
    shutdown: CancellationToken,
}

/// A session and the connection loop that serves it. Dropping it stops the
/// loop.
struct OpenSession {
    /// What the requests of the session use.
    session: HttpSession,
    /// The connection loop.
    handle: ServerHandle,
}

/// What each request of a session uses.
#[derive(Clone)]
struct HttpSession {
    /// Timestamp of the last observed activity for the session.
    last_activity: Arc<sync::Mutex<Instant>>,
    /// Sender feeding the session's connection loop.
    incoming_tx: mpsc::Sender<IncomingMessage>,
    /// Outbound routing shared with the session's transport.
    routes: SessionRoutes,
    /// MCP protocol version negotiated for this session.
    protocol_version: ProtocolVersion,
    /// Authenticated subject the session is bound to.
    ///
    /// Recorded from the [`AuthInfo`] request extension at initialize when the
    /// auth middleware is installed. Subsequent requests for the session
    /// must authenticate as the same subject; mismatches are rejected with
    /// `403 Forbidden` so a session id cannot be replayed with a different
    /// identity's token.
    auth_subject: Option<String>,
}

impl HttpSession {
    /// Forward a message to the session's connection loop.
    ///
    /// Returns false if the connection loop has shut down.
    async fn forward(&self, message: JSONRPCMessage, extensions: http::Extensions) -> bool {
        self.incoming_tx
            .clone()
            .send(IncomingMessage {
                message,
                extensions,
            })
            .await
            .is_ok()
    }

    /// Refuse a request that states another protocol version than the
    /// session, or comes from another subject. A missing version header is
    /// accepted, per the streamable HTTP specification.
    fn check(&self, parts: &Parts) -> StdResult<(), Box<Response>> {
        if let Some(version) = parts.headers.get(PROTOCOL_VERSION)
            && version != self.protocol_version.as_str()
        {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "Protocol version does not match session",
            ));
        }
        if self.auth_subject.is_some() && self.auth_subject != auth_subject(&parts.extensions) {
            return Err(refuse(
                StatusCode::FORBIDDEN,
                "Session is bound to a different subject",
            ));
        }
        Ok(())
    }
}

impl LegacySessions {
    /// Create the sessions of `server`, which end when `shutdown` fires and
    /// [`Self::shutdown`] runs.
    pub fn new(server: Server, shutdown: CancellationToken) -> Self {
        let sessions = Self {
            sessions: Arc::new(DashMap::new()),
            server,
            shutdown,
        };
        let expiring = sessions.clone();
        tokio::spawn(async move {
            let mut interval = interval(CLEANUP_INTERVAL);
            while expiring
                .shutdown
                .run_until_cancelled(interval.tick())
                .await
                .is_some()
            {
                expiring.remove_inactive();
            }
        });
        sessions
    }

    /// End the sessions without recent activity. A live SSE stream keeps its
    /// session.
    fn remove_inactive(&self) {
        self.sessions.retain(|id, open| {
            let last_activity = *open
                .session
                .last_activity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let keep =
                last_activity.elapsed() <= SESSION_TIMEOUT || open.session.routes.stream_alive();
            if !keep {
                debug!("Removing expired session: {id}");
                open.session.routes.close();
            }
            keep
        });
    }

    /// End one session, and the requests that wait for it.
    fn remove(&self, id: &str) {
        if let Some((_, open)) = self.sessions.remove(id) {
            open.session.routes.close();
        }
    }

    /// Send a server-wide notification to every session, subject to its
    /// negotiated capabilities.
    pub fn notify(&self, notification: &ServerNotification) {
        for open in self.sessions.iter() {
            open.handle.send_server_notification(notification);
        }
    }

    /// End every session, and wait until each handler has shut down.
    pub async fn shutdown(&self) {
        let ids: Vec<String> = self
            .sessions
            .iter()
            .map(|open| open.key().clone())
            .collect();
        let open = ids.iter().filter_map(|id| self.sessions.remove(id));
        join_all(open.map(|(id, open)| async move {
            if let Err(error) = open.handle.stop().await {
                error!("Session {id} failed: {error}");
            }
            open.session.routes.close();
        }))
        .await;
    }

    /// Return the session of a request, and record its activity.
    fn session(&self, parts: &Parts) -> StdResult<(String, HttpSession), Box<Response>> {
        let id = parts
            .headers
            .get(SESSION_ID)
            .and_then(|id| id.to_str().ok())
            .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "Missing session ID"))?;
        let session = self
            .sessions
            .get(id)
            .map(|open| open.session.clone())
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "Session not found"))?;
        session.check(parts)?;
        *session
            .last_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Instant::now();
        Ok((id.to_owned(), session))
    }

    /// Handle one POSTed message.
    pub async fn post(&self, parts: Parts, message: JSONRPCMessage) -> Response {
        // An initialize ignores a client-supplied session ID: the server
        // generates the IDs.
        let message = match message {
            JSONRPCMessage::Request(request) if request.request.method == "initialize" => {
                return self.initialize(request, parts.extensions).await;
            }
            message => message,
        };
        let (id, session) = match self.session(&parts) {
            Ok(session) => session,
            Err(refusal) => return *refusal,
        };
        let request_id = match &message {
            JSONRPCMessage::Request(request) => &request.id,
            JSONRPCMessage::Notification(notification) => {
                // A cancellation releases the POST waiting on the cancelled
                // request: the connection loop suppresses the response.
                if let Some(request_id) = cancelled_request(notification) {
                    session.routes.pending.remove(&request_id);
                }
                session.forward(message, parts.extensions).await;
                return StatusCode::ACCEPTED.into_response();
            }
            JSONRPCMessage::Response(_) => {
                session.forward(message, parts.extensions).await;
                return StatusCode::ACCEPTED.into_response();
            }
        };

        let response = session.routes.wait_for(request_id.clone());
        if !session.forward(message, parts.extensions).await {
            self.remove(&id);
        }
        match response.await {
            Ok(response) => Json(response).into_response(),
            Err(_) if self.sessions.contains_key(&id) => {
                // The client cancelled the request.
                StatusCode::ACCEPTED.into_response()
            }
            Err(_) => (StatusCode::NOT_FOUND, "Session terminated").into_response(),
        }
    }

    /// Open a session for an initialize request. A request that fails, or
    /// whose client goes away, leaves none.
    async fn initialize(&self, request: JSONRPCRequest, extensions: http::Extensions) -> Response {
        if self.sessions.len() >= MAX_SESSIONS {
            return (StatusCode::SERVICE_UNAVAILABLE, "Too many sessions").into_response();
        }

        let id = Uuid::new_v4().to_string();
        let (mut incoming_tx, incoming_rx) = mpsc::channel(SESSION_INCOMING_BUFFER);
        let routes = SessionRoutes::default();
        let response = routes.wait_for(request.id.clone());
        let transport = SessionTransport {
            incoming_rx: Some(incoming_rx),
            routes: routes.clone(),
            session_id: id.clone(),
        };
        let handle =
            match ServerHandle::from_transport(self.server.clone(), Box::new(transport)).await {
                Ok(handle) => handle,
                Err(error) => {
                    error!("Failed to start HTTP session connection: {error}");
                    return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to start session")
                        .into_response();
                }
            };

        let auth_subject = auth_subject(&extensions);
        let initialize = IncomingMessage {
            message: JSONRPCMessage::Request(request),
            extensions,
        };
        incoming_tx.send(initialize).await.ok();
        let response = match self.shutdown.run_until_cancelled(response).await {
            Some(Ok(response)) => response,
            Some(Err(_)) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "No response from server")
                    .into_response();
            }
            None => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };

        // Only a successful handshake has a version.
        let Some(protocol_version) = negotiated_version(&response) else {
            return Json(response).into_response();
        };
        let headers = [
            (SESSION_ID, id.clone()),
            (PROTOCOL_VERSION, protocol_version.to_string()),
        ];
        let session = HttpSession {
            last_activity: Arc::new(sync::Mutex::new(Instant::now())),
            incoming_tx,
            routes,
            protocol_version,
            auth_subject,
        };
        self.sessions
            .insert(id.clone(), OpenSession { session, handle });
        if self.shutdown.is_cancelled() {
            // The shutdown may have missed the new session.
            self.remove(&id);
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        (headers, Json(response)).into_response()
    }

    /// Open the standing SSE stream of a session.
    ///
    /// A reconnecting client replaces its previous stream, and receives the
    /// retained events after its `Last-Event-ID`.
    pub fn get(&self, parts: &Parts) -> Response {
        if !accepts_event_stream(&parts.headers) {
            return (
                StatusCode::NOT_ACCEPTABLE,
                "Accept must include text/event-stream",
            )
                .into_response();
        }
        let (_, session) = match self.session(parts) {
            Ok(session) => session,
            Err(refusal) => return *refusal,
        };
        let last_event_id = parts
            .headers
            .get("Last-Event-ID")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let stream = session
            .routes
            .attach_stream(last_event_id)
            .map(|(id, message)| {
                let data = serde_json::to_string(&message).expect("serialize JSON-RPC message");
                Ok::<_, Error>(Event::default().id(id.to_string()).data(data))
            });
        Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response()
    }

    /// End a session at the request of its client.
    pub fn delete(&self, parts: &Parts) -> Response {
        match self.session(parts) {
            Ok((id, _)) => {
                self.remove(&id);
                StatusCode::NO_CONTENT.into_response()
            }
            Err(refusal) => *refusal,
        }
    }
}

/// Build the response that refuses a request.
fn refuse(status: StatusCode, reason: &'static str) -> Box<Response> {
    Box::new((status, reason).into_response())
}

/// Return whether a client accepts an SSE stream.
fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|accept| accept.to_str().ok())
        .is_some_and(|accept| accept.contains("text/event-stream") || accept.contains("*/*"))
}

/// Read the negotiated version from a successful initialize response.
fn negotiated_version(message: &JSONRPCMessage) -> Option<ProtocolVersion> {
    let JSONRPCMessage::Response(JSONRPCResponse::Result(response)) = message else {
        return None;
    };
    let version = response.result.other.get("protocolVersion")?.as_str()?;
    Some(version.into())
}

/// Routes outbound messages from a session's connection loop to the HTTP
/// request waiting for them, or to the standing SSE stream.
#[derive(Clone, Default)]
struct SessionRoutes {
    /// Pending request responses keyed by JSON-RPC request id.
    pending: Arc<DashMap<RequestId, oneshot::Sender<JSONRPCMessage>>>,
    /// Standing SSE stream state: live sender, event ids, and replay buffer.
    stream: Arc<sync::Mutex<StreamState>>,
}

/// SSE stream state for one session.
#[derive(Default)]
struct StreamState {
    /// Live stream sender, when a GET stream is open.
    tx: Option<mpsc::Sender<(u64, JSONRPCMessage)>>,
    /// Id assigned to the most recent event.
    last_id: u64,
    /// Recent events retained for `Last-Event-ID` replay.
    replay: VecDeque<(u64, JSONRPCMessage)>,
}

impl SessionRoutes {
    /// Return the response that will answer the request `id`. It fails when
    /// the client cancels the request or the session ends.
    fn wait_for(&self, id: RequestId) -> oneshot::Receiver<JSONRPCMessage> {
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        rx
    }

    /// End every waiting request and the standing stream.
    fn close(&self) {
        self.pending.clear();
        self.stream.lock().unwrap_or_else(|e| e.into_inner()).tx = None;
    }

    /// Deliver one outbound message from the connection loop.
    fn deliver(&self, message: JSONRPCMessage) {
        if let JSONRPCMessage::Response(response) = &message {
            let id = match response {
                JSONRPCResponse::Result(result) => Some(result.id.clone()),
                JSONRPCResponse::Error(error) => error.id.clone(),
            };
            if let Some(id) = id
                && let Some((_, tx)) = self.pending.remove(&id)
            {
                tx.send(message).ok();
                return;
            }
        }
        self.send_to_stream(message);
    }

    /// Record a message in the replay buffer and forward it to the standing
    /// SSE stream, if one is open.
    fn send_to_stream(&self, message: JSONRPCMessage) {
        let mut state = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        state.last_id += 1;
        let id = state.last_id;
        state.replay.push_back((id, message.clone()));
        if state.replay.len() > SSE_REPLAY_CAPACITY {
            state.replay.pop_front();
        }
        if let Some(tx) = state.tx.as_mut()
            && tx.try_send((id, message)).is_err()
        {
            // Stalled or disconnected consumer: drop the stream. The client
            // reconnects and resumes from its Last-Event-ID via replay.
            state.tx = None;
        }
    }

    /// Install a new standing SSE stream, replacing any previous one, and
    /// queue replayable events newer than `last_event_id`.
    fn attach_stream(&self, last_event_id: Option<u64>) -> mpsc::Receiver<(u64, JSONRPCMessage)> {
        let (mut tx, rx) = mpsc::channel(SSE_STREAM_CAPACITY);
        let mut state = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = last_event_id {
            for (id, message) in &state.replay {
                if *id > last {
                    tx.try_send((*id, message.clone())).ok();
                }
            }
        }
        state.tx = Some(tx);
        rx
    }

    /// Whether a live SSE stream is currently attached.
    ///
    /// Clears the stream slot if the consumer has gone away.
    fn stream_alive(&self) -> bool {
        let mut state = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        match state.tx.as_ref() {
            Some(tx) if tx.is_closed() => {
                state.tx = None;
                false
            }
            Some(_) => true,
            None => false,
        }
    }
}

/// Transport bridging one HTTP session to its connection loop.
struct SessionTransport {
    /// Messages POSTed by the client for this session.
    incoming_rx: Option<mpsc::Receiver<IncomingMessage>>,
    /// Outbound routing back to HTTP requests and the SSE stream.
    routes: SessionRoutes,
    /// Session id, used as the connection's remote address.
    session_id: String,
}

#[async_trait]
impl Transport for SessionTransport {
    async fn connect(&mut self) -> Result<()> {
        Ok(())
    }

    fn framed(mut self: Box<Self>) -> Result<Box<dyn TransportStream>> {
        let incoming_rx = self.incoming_rx.take().ok_or(Error::ConnectionClosed)?;
        Ok(Box::new(SessionTransportStream {
            incoming_rx,
            routes: self.routes.clone(),
        }))
    }

    fn remote_addr(&self) -> String {
        format!("http:{}", self.session_id)
    }
}

/// Stream/sink pair for one session's connection loop.
struct SessionTransportStream {
    /// Messages POSTed by the client.
    incoming_rx: mpsc::Receiver<IncomingMessage>,
    /// Outbound routing back to HTTP requests and the SSE stream.
    routes: SessionRoutes,
}

impl Stream for SessionTransportStream {
    type Item = Result<IncomingMessage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.incoming_rx
            .poll_next_unpin(cx)
            .map(|message| message.map(Ok))
    }
}

impl Sink<JSONRPCMessage> for SessionTransportStream {
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: JSONRPCMessage) -> Result<()> {
        self.routes.deliver(item);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl TransportStream for SessionTransportStream {}

impl Drop for SessionTransportStream {
    fn drop(&mut self) {
        // The connection loop is gone, and answers nothing more.
        self.routes.close();
    }
}

#[cfg(test)]
mod tests {
    use tmcp::schema::{
        JSONRPC_VERSION, JSONRPCNotification, JSONRPCResult, JSONRPCResultResponse, Notification,
    };

    use super::*;

    fn notification(method: &str) -> JSONRPCMessage {
        JSONRPCMessage::Notification(JSONRPCNotification {
            jsonrpc: JSONRPC_VERSION.to_string(),
            notification: Notification {
                method: method.to_string(),
                params: None,
            },
        })
    }

    #[test]
    fn routes_deliver_response_to_pending_request() {
        let routes = SessionRoutes::default();
        let (tx, mut rx) = oneshot::channel();
        let id = RequestId::Number(7);
        routes.pending.insert(id.clone(), tx);

        let response = JSONRPCMessage::Response(JSONRPCResponse::Result(JSONRPCResultResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: JSONRPCResult {
                _meta: None,
                other: Default::default(),
            },
        }));
        routes.deliver(response);

        assert!(rx.try_recv().is_ok());
        assert!(routes.pending.is_empty());
    }

    #[test]
    fn routes_send_notifications_to_stream_with_event_ids() {
        let routes = SessionRoutes::default();
        let mut rx = routes.attach_stream(None);

        routes.deliver(notification("notifications/tools/list_changed"));
        routes.deliver(notification("notifications/prompts/list_changed"));

        let (id1, _) = rx.try_recv().unwrap();
        let (id2, _) = rx.try_recv().unwrap();
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
    }

    #[test]
    fn replay_resumes_from_last_event_id() {
        let routes = SessionRoutes::default();

        // Events delivered with no stream attached are retained for replay.
        routes.deliver(notification("notifications/one"));
        routes.deliver(notification("notifications/two"));
        routes.deliver(notification("notifications/three"));

        let mut rx = routes.attach_stream(Some(1));
        let (id2, msg2) = rx.try_recv().unwrap();
        let (id3, _) = rx.try_recv().unwrap();
        assert_eq!(id2, 2);
        assert_eq!(id3, 3);
        let JSONRPCMessage::Notification(n) = msg2 else {
            panic!("expected notification");
        };
        assert_eq!(n.notification.method, "notifications/two");
    }

    #[test]
    fn replay_buffer_is_bounded() {
        let routes = SessionRoutes::default();
        for _ in 0..(SSE_REPLAY_CAPACITY + 10) {
            routes.deliver(notification("notifications/n"));
        }
        let state = routes.stream.lock().unwrap();
        assert_eq!(state.replay.len(), SSE_REPLAY_CAPACITY);
    }

    #[test]
    fn stream_alive_clears_dropped_consumers() {
        let routes = SessionRoutes::default();
        let rx = routes.attach_stream(None);
        assert!(routes.stream_alive());
        drop(rx);
        assert!(!routes.stream_alive());
        // The dead slot is cleared.
        assert!(routes.stream.lock().unwrap().tx.is_none());
    }
}
