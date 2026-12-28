//! The session of a legacy HTTP client: its headers, the standing SSE GET
//! stream that carries the messages which answer no POST, and the resumption
//! of the SSE streams that end early.

use std::{
    mem,
    pin::pin,
    str,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use bytes::{Buf, Bytes};
use eventsource_stream::Eventsource;
use futures::{StreamExt, TryStreamExt};
use reqwest::Response;
use serde_json::Value;
use tmcp::{
    Error, Result,
    schema::{JSONRPCMessage, JSONRPCResponse},
};
use tokio::{sync::Notify, time::sleep};
use tracing::debug;

use crate::http::client::Connection;

/// The initial delay before a stream connects again, unless the server sets a
/// time.
const RECONNECT_MIN: Duration = Duration::from_millis(250);
/// The longest delay that the client chooses itself.
const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// How many connections in a row can bring no event before the client gives
/// up on a response.
const MAX_RESUMPTIONS: u32 = 5;
/// Longer than any line with a valid `retry` field.
const RETRY_LINE: usize = 32;
/// The byte order mark, which can open an SSE stream and is no part of it.
const BYTE_ORDER_MARK: &[u8] = b"\xEF\xBB\xBF";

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
}

impl LegacySession {
    /// Return whether the server has answered an `initialize` request.
    pub fn is_initialized(&self) -> bool {
        self.lock().version.is_some()
    }

    /// Return whether the server has named the session.
    pub fn is_named(&self) -> bool {
        self.lock().id.is_some()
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

    /// Return the headers of a GET stream after the event `last_event_id`.
    fn stream_headers(&self, last_event_id: Option<&String>) -> Result<HeaderMap> {
        let state = self.lock();
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("mcp-protocol-version", state.version.as_ref()),
            ("mcp-session-id", state.id.as_ref()),
            ("last-event-id", last_event_id),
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

/// The place of the client in one SSE stream, over all its connections.
#[derive(Default)]
pub struct SseCursor {
    /// The ID of the last event, after which the server can go on.
    last_event_id: Option<String>,
    /// How long the server wants the client to wait before it connects again.
    retry: Arc<Mutex<Option<Duration>>>,
    /// How many connections in a row brought no event.
    fruitless: u32,
}

impl SseCursor {
    /// Give the messages of `response` to `take`, until it returns true or
    /// the response ends.
    ///
    /// # Errors
    ///
    /// Returns a transport error when the response breaks off.
    pub async fn read(
        &mut self,
        response: Response,
        mut take: impl FnMut(JSONRPCMessage) -> bool,
    ) -> Result<()> {
        // The parser panics on a byte order mark, and drops a `retry` field
        // that comes without data.
        let mut opening = Opening::default();
        let mut fields = RetryFields {
            line: Vec::new(),
            retry: Arc::clone(&self.retry),
        };
        let bytes = response
            .bytes_stream()
            .map_ok(move |bytes| opening.strip(bytes))
            .inspect_ok(move |bytes| fields.read(bytes));
        let mut events = pin!(bytes.eventsource());
        while let Some(event) = events.next().await {
            let event = event.map_err(|error| {
                Error::Transport(format!("The response stream failed: {error}"))
            })?;
            self.fruitless = 0;
            if !event.id.is_empty() {
                self.last_event_id = Some(event.id);
            }
            if let Ok(message) = serde_json::from_str(&event.data)
                && take(message)
            {
                break;
            }
        }
        Ok(())
    }

    /// Connect again to a response stream that ended without its response.
    ///
    /// # Errors
    ///
    /// Returns `lost`, the way the stream ended, when the stream has no event
    /// IDs, when the server refuses, or when nothing more arrives.
    pub async fn resume(&mut self, connection: &Connection, lost: Error) -> Result<Response> {
        while self.last_event_id.is_some() && self.fruitless < MAX_RESUMPTIONS {
            self.wait().await;
            // A lost connection and a server error can pass.
            let Ok(response) = self.connect(connection).await else {
                continue;
            };
            debug!("A resumed stream: HTTP {}", response.status());
            if response.status().is_success() {
                return Ok(response);
            }
            if response.status().is_client_error() {
                break;
            }
        }
        Err(lost)
    }

    /// Wait until the client may connect again: for the time that the server
    /// set, and longer after each connection that brought no event.
    async fn wait(&mut self) {
        let retry = *self.retry.lock().expect("the retry time is not poisoned");
        let backoff = RECONNECT_MIN
            .saturating_mul(2_u32.saturating_pow(self.fruitless))
            .min(RECONNECT_MAX);
        let delay = match retry {
            Some(retry) if self.fruitless == 0 => retry,
            Some(retry) => retry.max(backoff),
            None => backoff,
        };
        self.fruitless = self.fruitless.saturating_add(1);
        sleep(delay).await;
    }

    /// Open a GET stream after the last event.
    async fn connect(&self, connection: &Connection) -> Result<Response> {
        let mut headers = connection.static_headers.clone();
        let last_event_id = self.last_event_id.as_ref();
        headers.extend(connection.session.stream_headers(last_event_id)?);
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        connection.attach_bearer(&mut headers).await?;
        connection
            .client
            .get(&connection.endpoint)
            .headers(headers)
            .send()
            .await
            .map_err(|error| Error::Transport(error.to_string()))
    }
}

/// Removes the byte order marks that open an SSE stream. Only one is valid,
/// but the parser panics on any that it sees first.
#[derive(Default)]
struct Opening {
    /// The last bytes, while they can still become a mark.
    held: Vec<u8>,
    /// Whether the stream is past the marks.
    passed: bool,
}

impl Opening {
    /// Return the next bytes of the stream without the marks.
    fn strip(&mut self, bytes: Bytes) -> Bytes {
        if self.passed {
            return bytes;
        }
        self.held.extend_from_slice(&bytes);
        let mut first = Bytes::from(mem::take(&mut self.held));
        while first.starts_with(BYTE_ORDER_MARK) {
            first.advance(BYTE_ORDER_MARK.len());
        }
        if BYTE_ORDER_MARK.starts_with(&first) {
            self.held = first.into();
            return Bytes::new();
        }
        self.passed = true;
        first
    }
}

/// Reads the `retry` fields from the bytes of an SSE stream.
struct RetryFields {
    /// The start of the current line.
    line: Vec<u8>,
    /// The time of the last field.
    retry: Arc<Mutex<Option<Duration>>>,
}

impl RetryFields {
    /// Read the next bytes of the stream.
    fn read(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if matches!(byte, b'\r' | b'\n') {
                if let Some(retry) = parse_retry(&self.line) {
                    *self.retry.lock().expect("the retry time is not poisoned") = Some(retry);
                }
                self.line.clear();
            } else if self.line.len() < RETRY_LINE {
                self.line.push(*byte);
            }
        }
    }
}

/// Parse a line with a `retry` field.
fn parse_retry(line: &[u8]) -> Option<Duration> {
    let value = str::from_utf8(line).ok()?.strip_prefix("retry:")?;
    let millis = value.strip_prefix(' ').unwrap_or(value).parse().ok()?;
    Some(Duration::from_millis(millis))
}

/// Keep the GET stream of the session connected.
///
/// It waits until the server names a session, and connects again whenever the
/// stream ends, unless the server has no such stream, or no longer the
/// session.
pub async fn run_event_stream(connection: &Connection) {
    connection.session.named.notified().await;
    let mut cursor = SseCursor::default();
    loop {
        let connected_at = Instant::now();
        let end = match cursor.connect(connection).await {
            Ok(response)
                if matches!(
                    response.status(),
                    StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_FOUND
                ) =>
            {
                return;
            }
            Ok(response) if response.status().is_success() => {
                let forward = |message| {
                    connection.forward(message);
                    false
                };
                cursor.read(response, forward).await
            }
            Ok(response) => Err(Error::Transport(format!("HTTP {}", response.status()))),
            Err(error) => Err(error),
        };
        debug!("The GET stream ended: {end:?}");
        // A quiet stream that stayed up for a while is no failure.
        if connected_at.elapsed() >= RECONNECT_MAX {
            cursor.fruitless = 0;
        }
        cursor.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use futures::stream;
    use reqwest::Body;

    use super::*;

    #[test]
    fn byte_order_marks_are_removed_only_from_the_start() {
        for (chunks, rest) in [
            (vec!["\u{feff}data".as_bytes()], "data"),
            (vec![b"\xEF", b"", b"\xBB", b"\xBFda", b"ta"], "data"),
            (vec![b"d", b"ata"], "data"),
            (
                vec![
                    b"\xEF",
                    "\u{feff}".as_bytes().get(1..).unwrap(),
                    "\u{feff}".as_bytes(),
                ],
                "",
            ),
            (vec![b"data", "\u{feff}".as_bytes()], "data\u{feff}"),
            (vec![b"\xEF", b"\xBC\x9A"], "\u{ff1a}"),
        ] {
            let mut opening = Opening::default();
            let read: Vec<u8> = chunks
                .iter()
                .flat_map(|chunk| opening.strip(Bytes::copy_from_slice(chunk)))
                .collect();
            assert_eq!(str::from_utf8(&read), Ok(rest), "{chunks:?}");
        }
    }

    #[tokio::test]
    async fn a_stream_can_open_with_several_byte_order_marks() {
        let event = "data: {\"jsonrpc\": \"2.0\", \"id\": 1, \"result\": {}}\n\n";
        for marks in 0..4 {
            let text = "\u{feff}".repeat(marks) + event;
            for size in [1, 2, 3, 4, text.len()] {
                let chunks: Vec<_> = text
                    .as_bytes()
                    .chunks(size)
                    .map(|chunk| Ok::<_, Infallible>(Bytes::copy_from_slice(chunk)))
                    .collect();
                let body = Body::wrap_stream(stream::iter(chunks));
                let response = Response::from(http::Response::new(body));
                let mut messages = 0;
                let count = |_| {
                    messages += 1;
                    false
                };
                SseCursor::default().read(response, count).await.unwrap();
                assert_eq!(messages, 1, "{marks} marks in chunks of {size}");
            }
        }
    }

    #[test]
    fn retry_fields_are_read_across_chunks_and_line_ends() {
        let mut fields = RetryFields {
            line: Vec::new(),
            retry: Arc::default(),
        };
        for (chunk, retry) in [
            ("retry: 50", None),
            ("0\r\n\r\n", Some(500)),
            ("data: retry: 7\n", Some(500)),
            ("retry: soon\n", Some(500)),
            ("retry:20\r", Some(20)),
            ("retry: 99999999999999999999999999999999\n", Some(20)),
        ] {
            fields.read(chunk.as_bytes());
            let read = *fields.retry.lock().unwrap();
            assert_eq!(read, retry.map(Duration::from_millis), "{chunk:?}");
        }
    }
}
