//! The session of a legacy HTTP client: its headers, and the standing SSE
//! GET stream that carries the messages which answer no POST.

use std::{
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde_json::Value;
use tmcp::{
    Error, Result,
    schema::{JSONRPCMessage, JSONRPCResponse},
};
use tokio::{sync::Notify, time::sleep};
use tracing::debug;

use crate::http::client::Connection;

/// The initial delay between attempts to connect the GET stream.
const RECONNECT_MIN: Duration = Duration::from_millis(250);
/// The longest delay between attempts to connect the GET stream.
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// The session of one connection. It is empty until a server answers an
/// `initialize` request, and so stays empty on a modern connection.
#[derive(Default)]
pub struct LegacySession {
    /// What the server has told the client so far.
    state: Mutex<SessionState>,
    /// Signalled when the server names the session.
    named: Notify,
}

/// The state of a [`LegacySession`].
#[derive(Default)]
struct SessionState {
    /// The negotiated protocol version.
    version: Option<String>,
    /// The session ID, unless the server keeps no sessions.
    id: Option<String>,
    /// The ID of the last SSE event, from which the server can replay.
    last_event_id: Option<String>,
}

impl LegacySession {
    /// Return whether the server has answered an `initialize` request.
    pub fn is_initialized(&self) -> bool {
        self.lock().version.is_some()
    }

    /// Add the version and session headers of a POST that sends `message`.
    pub fn add_headers(&self, message: &JSONRPCMessage, headers: &mut HeaderMap) -> Result<()> {
        let state = self.lock();
        let requested = initialize_param(message).and_then(Value::as_str);
        if let Some(version) = requested.or(state.version.as_deref()) {
            insert(headers, "mcp-protocol-version", version)?;
        }
        if let Some(id) = &state.id {
            insert(headers, "mcp-session-id", id)?;
        }
        Ok(())
    }

    /// Open the session when `message` is the result of the `initialize`
    /// request `request`, in an HTTP response with `headers`.
    pub fn observe(&self, request: &JSONRPCMessage, message: &JSONRPCMessage, headers: &HeaderMap) {
        if initialize_param(request).is_none() {
            return;
        }
        let JSONRPCMessage::Response(JSONRPCResponse::Result(response)) = message else {
            return;
        };
        let version = response.result.other.get("protocolVersion");
        let Some(version) = version.and_then(Value::as_str) else {
            return;
        };
        let id = headers
            .get("mcp-session-id")
            .and_then(|id| id.to_str().ok());
        let mut state = self.lock();
        state.version = Some(version.to_owned());
        if let Some(id) = id {
            state.id = Some(id.to_owned());
            self.named.notify_one();
        }
    }

    /// Record the ID of an SSE event, if it has one.
    pub fn record_event(&self, id: String) {
        if !id.is_empty() {
            self.lock().last_event_id = Some(id);
        }
    }

    /// Return the headers that resume the GET stream.
    fn stream_headers(&self) -> Result<HeaderMap> {
        let state = self.lock();
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("mcp-protocol-version", &state.version),
            ("mcp-session-id", &state.id),
            ("last-event-id", &state.last_event_id),
        ] {
            if let Some(value) = value {
                insert(&mut headers, name, value)?;
            }
        }
        Ok(headers)
    }

    /// Lock the state.
    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().expect("the session is not poisoned")
    }
}

/// Insert one header, whose value comes from the server or the caller.
fn insert(headers: &mut HeaderMap, name: &'static str, value: &str) -> Result<()> {
    let value = HeaderValue::from_str(value)
        .map_err(|_| Error::Transport(format!("invalid {name} header")))?;
    headers.insert(HeaderName::from_static(name), value);
    Ok(())
}

/// Return the requested version of an `initialize` request.
fn initialize_param(message: &JSONRPCMessage) -> Option<&Value> {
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
        .get("protocolVersion")
}

/// Why a GET stream ended.
enum StreamEnd {
    /// The server has no GET stream.
    Unsupported,
    /// The stream was open, and closed.
    Closed,
}

/// Keep the GET stream of the session connected, with exponential backoff.
///
/// It waits until the server names a session, and connects again whenever the
/// stream ends. The server replays the missed events after `Last-Event-ID`.
pub async fn run_event_stream(connection: &Connection) {
    connection.session.named.notified().await;
    let mut backoff = RECONNECT_MIN;
    loop {
        let connected_at = Instant::now();
        match read_event_stream(connection).await {
            Ok(StreamEnd::Unsupported) => {
                debug!("The server has no GET stream");
                return;
            }
            Ok(StreamEnd::Closed) => debug!("The GET stream closed"),
            Err(error) => debug!("The GET stream failed: {error}"),
        }
        // A stream that stayed up for a while resets the backoff.
        if connected_at.elapsed() >= RECONNECT_MAX {
            backoff = RECONNECT_MIN;
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

/// Connect the GET stream, and forward its messages until it ends.
async fn read_event_stream(connection: &Connection) -> Result<StreamEnd> {
    let mut headers = connection.static_headers.clone();
    headers.extend(connection.session.stream_headers()?);
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/event-stream"),
    );
    connection.attach_bearer(&mut headers).await?;
    let response = connection
        .client
        .get(&connection.endpoint)
        .headers(headers)
        .send()
        .await
        .map_err(|error| Error::Transport(error.to_string()))?;
    let status = response.status();
    if status == StatusCode::METHOD_NOT_ALLOWED {
        return Ok(StreamEnd::Unsupported);
    }
    if !status.is_success() {
        return Err(Error::Transport(format!("HTTP {status}")));
    }
    let mut events = Box::pin(response.bytes_stream().eventsource());
    while let Some(event) = events.next().await {
        let event = event.map_err(|error| Error::Transport(error.to_string()))?;
        connection.session.record_event(event.id);
        if let Ok(message) = serde_json::from_str::<JSONRPCMessage>(&event.data) {
            connection.forward(message);
        }
    }
    Ok(StreamEnd::Closed)
}
