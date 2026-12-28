//! The sessions of the legacy era: one MCP connection for each session.
//!
//! An `initialize` POST opens a session. The session has its own handler and
//! its own connection loop, so its state is isolated from other clients:
//! - A POSTed request has a stream of its own, which takes the progress, the
//!   log messages, and the asks of its handler, and ends with its response. A
//!   response that comes first answers the POST as `application/json`.
//! - The messages that belong to no request go to the standing GET stream, and
//!   wait for it when none is open.
//! - The session retains the recent events of its streams. A GET with a
//!   `Last-Event-ID` resumes the stream of that event.
//! - A POSTed notification or response goes to the connection loop, and gets
//!   `202 Accepted`.
//! - A DELETE ends the session.

use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    pin::Pin,
    result::Result as StdResult,
    sync::{self, Arc, MutexGuard},
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    Json,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response, sse::Event},
};
use dashmap::DashMap;
use futures::{Sink, SinkExt, Stream, StreamExt, channel::mpsc, future::join_all, stream};
use tmcp::{
    Error, Result, Server, ServerHandle,
    schema::{
        JSONRPCMessage, JSONRPCRequest, JSONRPCResponse, ProtocolVersion, RequestId,
        ServerNotification,
    },
    transport::{IncomingMessage, RequestStream, Transport, TransportStream, error_response},
};
use tokio::time::{Instant, interval, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};
use uuid::Uuid;

use crate::{
    auth::server::AuthInfo,
    http::{
        headers::{PROTOCOL_VERSION, SESSION_ID, cancelled_request},
        modern::{RESPONSE_GRACE, event as sse_event, sse_response},
    },
};

/// Session inactivity timeout (1 hour).
const SESSION_TIMEOUT: Duration = Duration::from_secs(3600);

/// How often the server looks for inactive sessions.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum number of concurrent sessions. A new one then ends the idlest.
const MAX_SESSIONS: usize = 1024;

/// Messages queued towards a session's connection loop before POSTs wait.
const SESSION_INCOMING_BUFFER: usize = 64;

/// Events retained per session, for all its streams, for `Last-Event-ID`
/// replay.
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
    /// How often a silent SSE stream sends a keep-alive.
    keep_alive: Duration,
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
    /// Return the time of the last observed activity.
    fn last_activity(&self) -> Instant {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record activity.
    fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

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
    pub fn new(server: Server, shutdown: CancellationToken, keep_alive: Duration) -> Self {
        let sessions = Self {
            sessions: Arc::new(DashMap::new()),
            server,
            shutdown,
            keep_alive,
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

    /// End the sessions without recent activity. A client that waits for a
    /// response or reads a stream is active.
    fn remove_inactive(&self) {
        self.sessions.retain(|id, open| {
            if open.session.routes.is_read() {
                open.session.touch();
            }
            let keep = open.session.last_activity().elapsed() <= SESSION_TIMEOUT;
            if !keep {
                debug!("Removing expired session: {id}");
                open.session.routes.close();
            }
            keep
        });
    }

    /// Make room for a new session. At the limit, end the session that was
    /// idle longest. Returns false when every session is in use.
    fn make_room(&self) -> bool {
        if self.sessions.len() < MAX_SESSIONS {
            return true;
        }
        let idle = self
            .sessions
            .iter()
            .filter(|open| !open.session.routes.is_read());
        let idlest = idle
            .map(|open| (open.session.last_activity(), open.key().clone()))
            .min();
        let Some((_, id)) = idlest else {
            return false;
        };
        debug!("Ending the idlest session: {id}");
        self.remove(&id);
        true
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
        session.touch();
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
            JSONRPCMessage::Request(request) => request.id.clone(),
            JSONRPCMessage::Notification(notification) => {
                // A cancellation releases the POST waiting on the cancelled
                // request: the connection loop suppresses the response.
                if let Some(request_id) = cancelled_request(notification) {
                    session.routes.cancel(&request_id);
                }
                session.forward(message, parts.extensions).await;
                return StatusCode::ACCEPTED.into_response();
            }
            JSONRPCMessage::Response(_) => {
                session.forward(message, parts.extensions).await;
                return StatusCode::ACCEPTED.into_response();
            }
        };

        let Some((stream, mut events)) = session.routes.open(request_id.clone()) else {
            let error = Error::InvalidRequest("a request with this ID is in progress".to_owned());
            let refusal = JSONRPCMessage::Response(error_response(request_id, error));
            return (StatusCode::BAD_REQUEST, Json(refusal)).into_response();
        };
        let mut extensions = parts.extensions;
        let routes = session.routes.clone();
        extensions.insert(RequestStream::new(move |message| {
            routes.send(stream, message);
        }));
        if !session.forward(message, extensions).await {
            self.remove(&id);
        }

        // A client of 2025-11-25 expects that a silent stream opens with an
        // event ID and no data.
        let first = if session.protocol_version == ProtocolVersion::V2025_11_25 {
            match timeout(RESPONSE_GRACE, events.next()).await {
                Ok(first) => first,
                Err(_) => match session.routes.prime(stream) {
                    Some(id) => return self.primed_stream(&id, events),
                    None => events.next().await,
                },
            }
        } else {
            events.next().await
        };
        match first {
            Some(StreamEvent {
                message: response @ JSONRPCMessage::Response(_),
                ..
            }) => Json(response).into_response(),
            Some(first) => self.stream(stream::iter([first]).chain(events)),
            None if self.sessions.contains_key(&id) => {
                // The client cancelled the request.
                StatusCode::ACCEPTED.into_response()
            }
            None => (StatusCode::NOT_FOUND, "Session terminated").into_response(),
        }
    }

    /// Return the SSE response that carries `events`.
    fn stream(&self, events: impl Stream<Item = StreamEvent> + Send + 'static) -> Response {
        let events = events.map(|event| Ok::<_, Infallible>(event.encode()));
        sse_response(events, self.keep_alive)
    }

    /// Return the SSE response that opens with the event `id` without data,
    /// which [`Event`] cannot write, and goes on with `events`.
    fn primed_stream(
        &self,
        id: &str,
        events: impl Stream<Item = StreamEvent> + Send + 'static,
    ) -> Response {
        let opening = Ok(Bytes::from(format!("id: {id}\ndata: \n\n")));
        self.stream(events)
            .map(|body| Body::from_stream(stream::iter([opening]).chain(body.into_data_stream())))
    }

    /// Open a session for an initialize request. A request that fails, or
    /// whose client goes away, leaves none.
    async fn initialize(&self, request: JSONRPCRequest, extensions: http::Extensions) -> Response {
        if !self.make_room() {
            return (StatusCode::SERVICE_UNAVAILABLE, "Too many sessions").into_response();
        }

        let id = Uuid::new_v4().to_string();
        let (mut incoming_tx, incoming_rx) = mpsc::channel(SESSION_INCOMING_BUFFER);
        let routes = SessionRoutes::default();
        let Some((_, mut events)) = routes.open(request.id.clone()) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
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
        let response = match self.shutdown.run_until_cancelled(events.next()).await {
            Some(Some(event)) => event.message,
            Some(None) => {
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

    /// Open the standing SSE stream of a session, or resume the stream of the
    /// `Last-Event-ID`, with the retained events after it.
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
        let last = parts
            .headers
            .get("Last-Event-ID")
            .and_then(|id| id.to_str().ok())
            .and_then(parse_event_id);
        match session.routes.attach(last) {
            Some(events) => self.stream(events),
            None => *refuse(StatusCode::BAD_REQUEST, "No events after Last-Event-ID"),
        }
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
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|accept| accept.to_str().ok())
        .map(str::to_ascii_lowercase)
        .any(|accept| accept.contains("text/event-stream") || accept.contains("*/*"))
}

/// Read the negotiated version from a successful initialize response.
fn negotiated_version(message: &JSONRPCMessage) -> Option<ProtocolVersion> {
    let JSONRPCMessage::Response(JSONRPCResponse::Result(response)) = message else {
        return None;
    };
    let version = response.result.other.get("protocolVersion")?.as_str()?;
    Some(version.into())
}

/// The number of the standing stream of a session.
const STANDING: u64 = 0;

/// Routes the messages of a session to its SSE streams: one for each POSTed
/// request, and the standing stream of the GET.
#[derive(Clone, Default)]
struct SessionRoutes(Arc<sync::Mutex<RouteState>>);

/// The streams of one session.
struct RouteState {
    /// The streams that can still get messages, by number: the standing one,
    /// and one for each request without a response.
    streams: HashMap<u64, OpenStream>,
    /// The number of the newest stream.
    last_stream: u64,
    /// The number of the newest event of any stream.
    last_event: u64,
    /// The recent events of all streams, for a client that resumes one.
    recent: VecDeque<StreamEvent>,
    /// Whether the session has ended.
    closed: bool,
}

/// A stream that can still get messages, with or without a client that reads
/// it.
#[derive(Default)]
struct OpenStream {
    /// The request that the stream answers. The standing stream has none.
    request: Option<RequestId>,
    /// The response that carries the stream now.
    tx: Option<mpsc::Sender<StreamEvent>>,
    /// The number of the last event that a response took, or 0.
    sent: u64,
}

/// One event of a stream.
#[derive(Clone)]
struct StreamEvent {
    /// The stream.
    stream: u64,
    /// The number of the event in its session.
    number: u64,
    /// The message.
    message: JSONRPCMessage,
}

impl StreamEvent {
    /// Return the event in its SSE form. Its ID names the stream too, so that
    /// a `Last-Event-ID` finds it.
    fn encode(&self) -> Event {
        sse_event(&self.message).id(event_id(self.stream, self.number))
    }
}

/// Return the ID of the event `number` in the stream `stream`.
fn event_id(stream: u64, number: u64) -> String {
    format!("{stream}-{number}")
}

/// Parse the ID of an event into the numbers of its stream and itself.
fn parse_event_id(id: &str) -> Option<(u64, u64)> {
    let (stream, number) = id.split_once('-')?;
    Some((stream.parse().ok()?, number.parse().ok()?))
}

impl OpenStream {
    /// Send an event to the client that reads the stream.
    ///
    /// A client that is gone or too slow loses its connection. It resumes
    /// the stream after the last event that it got.
    fn send(&mut self, event: StreamEvent) {
        let number = event.number;
        if let Some(tx) = &mut self.tx
            && tx.try_send(event).is_ok()
        {
            self.sent = number;
        } else {
            self.tx = None;
        }
    }
}

impl Default for RouteState {
    fn default() -> Self {
        Self {
            streams: HashMap::from([(STANDING, OpenStream::default())]),
            last_stream: STANDING,
            last_event: 0,
            recent: VecDeque::new(),
            closed: false,
        }
    }
}

impl RouteState {
    /// Add an event to an open stream.
    fn push(&mut self, number: u64, message: JSONRPCMessage) {
        let Some(stream) = self.streams.get_mut(&number) else {
            return;
        };
        self.last_event += 1;
        // A response that comes first is the JSON body of its POST, which no
        // client can resume.
        let json = stream.sent == 0 && matches!(message, JSONRPCMessage::Response(_));
        let event = StreamEvent {
            stream: number,
            number: self.last_event,
            message,
        };
        if !json {
            self.recent.push_back(event.clone());
            if self.recent.len() > SSE_REPLAY_CAPACITY {
                self.recent.pop_front();
            }
        }
        stream.send(event);
    }

    /// Return the number of the stream that answers the request `id`.
    fn stream_of(&self, id: &RequestId) -> Option<u64> {
        self.streams
            .iter()
            .find(|(_, stream)| stream.request.as_ref() == Some(id))
            .map(|(number, _)| *number)
    }
}

impl SessionRoutes {
    /// Lock the streams.
    fn lock(&self) -> MutexGuard<'_, RouteState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Open the stream of the request `id`, and return its number and its
    /// events, or `None` while another request has this ID.
    ///
    /// The events end with the response, or without one when the client
    /// cancels the request or the session ends. In a session that has ended,
    /// they end at once.
    fn open(&self, id: RequestId) -> Option<(u64, mpsc::Receiver<StreamEvent>)> {
        let mut state = self.lock();
        if state.stream_of(&id).is_some() {
            return None;
        }
        let (tx, events) = mpsc::channel(SSE_STREAM_CAPACITY);
        state.last_stream += 1;
        let number = state.last_stream;
        if !state.closed {
            state.streams.insert(
                number,
                OpenStream {
                    request: Some(id),
                    tx: Some(tx),
                    sent: 0,
                },
            );
        }
        Some((number, events))
    }

    /// Send a message that belongs to the request of the stream `number`. A
    /// message after its response goes to the standing stream.
    fn send(&self, number: u64, message: JSONRPCMessage) {
        let mut state = self.lock();
        let open = state.streams.contains_key(&number);
        state.push(if open { number } else { STANDING }, message);
    }

    /// Return the ID of an event that opens a silent stream, or `None` for a
    /// stream that has ended or has events. The client can resume the stream
    /// after this event.
    fn prime(&self, number: u64) -> Option<String> {
        let mut state = self.lock();
        let state = &mut *state;
        let stream = state.streams.get_mut(&number)?;
        if stream.sent != 0 {
            return None;
        }
        state.last_event += 1;
        stream.sent = state.last_event;
        Some(event_id(number, stream.sent))
    }

    /// Deliver a message of the connection loop: a response to the stream of
    /// its request, which it ends, and any other message to the standing
    /// stream.
    fn deliver(&self, message: JSONRPCMessage) {
        let JSONRPCMessage::Response(response) = &message else {
            return self.send(STANDING, message);
        };
        let id = match response {
            JSONRPCResponse::Result(result) => Some(&result.id),
            JSONRPCResponse::Error(error) => error.id.as_ref(),
        };
        let mut state = self.lock();
        match id.and_then(|id| state.stream_of(id)) {
            Some(number) => {
                state.push(number, message);
                state.streams.remove(&number);
            }
            None => debug!("Dropping the response of a request that nobody waits for"),
        }
    }

    /// End the stream of a request that the client cancels.
    fn cancel(&self, id: &RequestId) {
        let mut state = self.lock();
        if let Some(number) = state.stream_of(id) {
            state.streams.remove(&number);
        }
    }

    /// Return the events of a stream for a new GET, which replaces the
    /// response that carried it: those after the event `last`, or for `None`
    /// those of the standing stream that no client got.
    ///
    /// Returns `None` when the stream has ended and has no more events.
    fn attach(&self, last: Option<(u64, u64)>) -> Option<mpsc::Receiver<StreamEvent>> {
        let mut state = self.lock();
        let state = &mut *state;
        let number = last.map_or(STANDING, |(stream, _)| stream);
        let mut ended = OpenStream::default();
        let open = state.streams.get_mut(&number);
        let is_open = open.is_some();
        let stream = open.unwrap_or(&mut ended);
        let after = last.map_or(stream.sent, |(_, event)| event);
        let mut missed = state
            .recent
            .iter()
            .filter(|event| event.stream == number && event.number > after)
            .peekable();
        if !is_open && missed.peek().is_none() {
            return None;
        }
        let (tx, events) = mpsc::channel(SSE_STREAM_CAPACITY);
        stream.tx = Some(tx);
        for event in missed {
            stream.send(event.clone());
        }
        Some(events)
    }

    /// Return whether a client reads a stream.
    fn is_read(&self) -> bool {
        let state = self.lock();
        let mut open = state.streams.values().filter_map(|s| s.tx.as_ref());
        open.any(|tx| !tx.is_closed())
    }

    /// End every stream.
    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.streams.clear();
        state.recent.clear();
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
    use std::future::pending;

    use serde_json::{Value, json};
    use tmcp::{
        ServerCtx, ServerHandler,
        schema::{ServerDescription, SupportedProtocolVersions},
    };
    use tokio::time::sleep;

    use super::*;

    /// Return the message in `value`.
    fn message(value: Value) -> JSONRPCMessage {
        serde_json::from_value(value).unwrap()
    }

    fn notification(method: &str) -> JSONRPCMessage {
        message(json!({"jsonrpc": "2.0", "method": method}))
    }

    fn response(id: u64) -> JSONRPCMessage {
        message(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
    }

    /// Return the numbers of the events that wait in a stream, and whether
    /// the stream has ended.
    fn drain(events: &mut mpsc::Receiver<StreamEvent>) -> (Vec<u64>, bool) {
        let mut numbers = Vec::new();
        loop {
            match events.try_recv() {
                Ok(event) => numbers.push(event.number),
                Err(error) => return (numbers, error.is_closed()),
            }
        }
    }

    #[test]
    fn a_response_ends_the_stream_of_its_request() {
        let routes = SessionRoutes::default();
        let (first, mut first_events) = routes.open(RequestId::Number(7)).unwrap();
        let (second, mut second_events) = routes.open(RequestId::Number(8)).unwrap();
        assert!(routes.open(RequestId::Number(7)).is_none());
        routes.send(first, notification("one"));
        routes.send(second, notification("two"));
        routes.deliver(response(7));
        assert_eq!(drain(&mut first_events), (vec![1, 3], true));
        assert_eq!(drain(&mut second_events), (vec![2], false));

        // A context that outlives its request uses the standing stream, and
        // a second response has no place to go.
        routes.send(first, notification("late"));
        routes.deliver(response(7));
        let mut standing = routes.attach(None).unwrap();
        assert_eq!(drain(&mut standing), (vec![4], false));
    }

    #[test]
    fn a_json_response_leaves_nothing_to_resume() {
        let routes = SessionRoutes::default();
        let (_, mut events) = routes.open(RequestId::Number(7)).unwrap();
        routes.deliver(response(7));
        assert_eq!(drain(&mut events), (vec![1], true));
        assert!(routes.lock().recent.is_empty());
    }

    #[test]
    fn the_recent_events_are_bounded() {
        let routes = SessionRoutes::default();
        for _ in 0..(SSE_REPLAY_CAPACITY + 10) {
            routes.deliver(notification("notifications/n"));
        }
        assert_eq!(routes.lock().recent.len(), SSE_REPLAY_CAPACITY);
    }

    #[test]
    fn a_stalled_stream_closes_and_resumes() {
        let routes = SessionRoutes::default();
        let mut events = routes.attach(None).unwrap();
        while routes.is_read() {
            routes.deliver(notification("notifications/n"));
        }
        let (numbers, ended) = drain(&mut events);
        assert!(ended);
        let last = *numbers.last().unwrap();
        let mut events = routes.attach(Some((STANDING, last))).unwrap();
        assert_eq!(drain(&mut events), (vec![last + 1], false));
    }

    #[test]
    fn a_closed_response_reads_no_stream() {
        let routes = SessionRoutes::default();
        let events = routes.attach(None).unwrap();
        assert!(routes.is_read());
        drop(events);
        assert!(!routes.is_read());
    }

    /// A server that never answers a custom request.
    struct Quiet;

    #[async_trait]
    impl ServerHandler for Quiet {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("quiet"))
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

    /// POST `value` with the session header `session`.
    async fn post(sessions: &LegacySessions, session: &str, value: Value) -> Response {
        let request = http::Request::post("/").header(SESSION_ID, session);
        let (parts, ()) = request.body(()).unwrap().into_parts();
        sessions.post(parts, message(value)).await
    }

    /// Return the sessions of a legacy server.
    fn quiet_sessions() -> LegacySessions {
        let server =
            Server::new(|| Quiet).with_protocol_versions(SupportedProtocolVersions::legacy_only());
        LegacySessions::new(server, CancellationToken::new(), Duration::from_secs(15))
    }

    /// Initialize a session of `version`, and return its ID.
    async fn open_session(sessions: &LegacySessions, version: &str) -> String {
        let initialize = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name": "raw", "version": "1"},
            },
        });
        let response = post(sessions, "", initialize).await;
        assert_eq!(response.status(), StatusCode::OK);
        response.headers()[SESSION_ID].to_str().unwrap().to_owned()
    }

    #[test]
    fn a_closed_session_opens_no_stream() {
        let routes = SessionRoutes::default();
        routes.close();
        let (_, mut events) = routes.open(RequestId::Number(7)).unwrap();
        assert_eq!(drain(&mut events), (vec![], true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_session_replaces_the_idlest_one_at_the_limit() {
        let sessions = quiet_sessions();
        let mut ids = Vec::new();
        for _ in 0..MAX_SESSIONS {
            ids.push(open_session(&sessions, "2025-11-25").await);
            sleep(Duration::from_millis(1)).await;
        }
        let read = sessions.sessions.get(&ids[0]).unwrap().session.clone();
        let _events = read.routes.attach(None).unwrap();
        open_session(&sessions, "2025-11-25").await;
        assert_eq!(sessions.sessions.len(), MAX_SESSIONS);
        assert!(sessions.sessions.contains_key(&ids[0]));
        assert!(!sessions.sessions.contains_key(&ids[1]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_request_keeps_its_session() {
        let sessions = quiet_sessions();
        let busy = open_session(&sessions, "2025-06-18").await;
        let idle = open_session(&sessions, "2025-06-18").await;
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "test/quiet"});
        timeout(SESSION_TIMEOUT * 2, post(&sessions, &busy, request))
            .await
            .expect_err("the request still waits");
        assert!(!sessions.sessions.contains_key(&idle));

        // The time of the session starts again when the request ends.
        sleep(SESSION_TIMEOUT / 2).await;
        assert!(sessions.sessions.contains_key(&busy));
        sleep(SESSION_TIMEOUT).await;
        assert!(!sessions.sessions.contains_key(&busy));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_request_gets_a_stream_that_can_resume() {
        let sessions = quiet_sessions();
        for (version, streams) in [("2025-11-25", true), ("2025-06-18", false)] {
            let session = open_session(&sessions, version).await;
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": "test/quiet"});
            let response = post(&sessions, &session, request);
            // Older clients do not expect an event without a message.
            let Ok(response) = timeout(RESPONSE_GRACE * 2, response).await else {
                assert!(!streams, "{version}");
                continue;
            };
            assert!(streams, "{version}");
            let first = response.into_body().into_data_stream().next().await;
            let first = first.unwrap().unwrap();
            assert_eq!(first, "id: 2-2\ndata: \n\n");
        }
    }
}
