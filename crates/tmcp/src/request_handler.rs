//! Request/response routing and tracking.
//!
//! This module provides the [`RequestHandler`] which correlates outgoing
//! requests with incoming responses, handles timeouts, and supports
//! cancellation.

use std::{
    fmt,
    future::{self, Future, poll_fn},
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use dashmap::DashMap;
use futures::{SinkExt, stream::SplitSink};
use serde::de::DeserializeOwned;
use tokio::{
    sync::{Mutex as TokioMutex, mpsc, oneshot},
    time::{Instant, Sleep, sleep_until},
};

use crate::{
    Error, Result,
    jsonrpc::request_params,
    legacy::stream::{RequestStream, withdrawal},
    schema::{
        ClientCapabilities, ClientRequest, ErrorObject, HEADER_MISMATCH, INVALID_PARAMS,
        Implementation, InputRequiredResult, JSONRPC_VERSION, JSONRPCMessage, JSONRPCRequest,
        JSONRPCResponse, LoggingLevel, METHOD_NOT_FOUND, MISSING_REQUIRED_CLIENT_CAPABILITY,
        MissingClientCapabilityData, ProtocolVersion, Request, RequestId, RequestMeta,
        RequestParams, ResultType, ServerRequest, TASKS_EXTENSION, UNSUPPORTED_PROTOCOL_VERSION,
        UnsupportedProtocolVersionData, legacy,
    },
    transport::TransportStream,
};

/// Default request timeout in milliseconds (30 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Timeout value that disables the deadline and waits for the peer or the
/// transport.
pub const NO_TIMEOUT_MS: u64 = 0;

/// Return how long to wait before the retry `round` of a request whose server
/// asks for no input, but only for its state: it is not ready yet.
pub fn state_retry_pause(round: usize) -> Duration {
    Duration::from_millis(100) * u32::try_from(round.min(10)).unwrap_or(10)
}

/// Return the deadline of a request in milliseconds.
///
/// A zero duration disables the deadline. A shorter duration than one
/// millisecond rounds up to one millisecond, so that it keeps a deadline.
pub fn timeout_millis(timeout: Duration) -> u64 {
    if timeout.is_zero() {
        NO_TIMEOUT_MS
    } else {
        u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    }
}

/// Transport sink type used by the request handler.
pub type TransportSink = Arc<TokioMutex<SplitSink<Box<dyn TransportStream>, JSONRPCMessage>>>;

/// Send `message` through `sink`, and flush it: the split sink reports a
/// refusal only then.
///
/// The transport refuses a message over its frame limit with
/// [`Error::InvalidMessageFormat`], and stays usable, so that error fails the
/// message and not the connection. Every other error is a failure of the
/// transport.
///
/// A send that its caller drops while the transport blocks leaves its message
/// in the sink, and the next send delivers it first. Its refusal concerns no
/// caller any more, and must not fail `message`.
pub async fn send_through(
    sink: &mut SplitSink<Box<dyn TransportStream>, JSONRPCMessage>,
    message: JSONRPCMessage,
) -> Result<()> {
    match poll_fn(|cx| sink.poll_ready_unpin(cx)).await {
        Err(error @ Error::InvalidMessageFormat { .. }) => {
            tracing::error!("An abandoned message was not sent: {error}");
        }
        ready => ready?,
    }
    sink.send(message).await
}

/// The sender of the cancellation notices of a connection.
///
/// Each notice is the ID of a request that the sender abandoned. The queue is
/// unbounded, so a notice never waits for capacity and is never dropped. It
/// holds at most one notice for each abandoned request.
pub type CancelSender = mpsc::UnboundedSender<RequestId>;

/// The protocol fields that a modern client puts in the `_meta` of each
/// request.
#[derive(Debug, Clone)]
pub struct ModernMeta {
    /// The protocol version of the connection.
    pub(crate) protocol_version: ProtocolVersion,
    /// The capabilities of the client.
    pub(crate) client_capabilities: ClientCapabilities,
    /// The client software, unless the client keeps it to itself.
    pub(crate) client_info: Option<Implementation>,
    /// The default log level of each request, from `Client::set_level`.
    pub(crate) log_level: Option<LoggingLevel>,
}

impl ModernMeta {
    /// Add the fields that `meta` does not set itself.
    fn apply(&self, meta: &mut RequestMeta) {
        meta.protocol_version
            .get_or_insert_with(|| self.protocol_version.clone());
        meta.client_capabilities
            .get_or_insert_with(|| Box::new(self.client_capabilities.clone()));
        if meta.client_info.is_none() {
            meta.client_info = self.client_info.clone().map(Box::new);
        }
        if meta.log_level.is_none() {
            meta.log_level = self.log_level;
        }
    }
}

/// The outcome that settles a request: the response, or a local failure.
type Outcome = Result<JSONRPCResponse>;

/// The pending slot of one outbound request, from before its send until its
/// response.
///
/// A slot that drops before its request settles, because the caller dropped
/// the request or its deadline passed, sends the cancellation notice of the
/// request.
struct Slot {
    /// The handler that owns the slot.
    handler: RequestHandler,
    /// The ID of the request.
    id: RequestId,
    /// Where to send the cancellation notice, or `None` when the request
    /// needs none. A handler with a stream sends the notice there.
    cancel: Option<CancelSender>,
}

impl Slot {
    /// Release the slot, and send the cancellation notice of a request that
    /// has not settled.
    fn release(&mut self) {
        let inner = &self.handler.inner;
        // Response dispatch removes the slot before it delivers the response,
        // and the end of the connection removes every slot. Only a request
        // that still owns its slot was abandoned.
        if inner.pending_requests.remove(&self.id).is_none() {
            return;
        }
        let Some(cancel) = self.cancel.take() else {
            return;
        };
        if let Some(stream) = &self.handler.stream {
            stream.send(withdrawal(self.id.clone()));
        } else if cancel.send(self.id.clone()).is_err() {
            tracing::debug!(
                "The connection closed before the cancellation of request {}",
                self.id
            );
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.release();
    }
}

/// The deadline of a request.
struct Deadline {
    /// The timer of the deadline.
    timer: Pin<Box<Sleep>>,
    /// The length of the deadline in milliseconds.
    timeout_ms: u64,
}

impl Deadline {
    /// Return the deadline `timeout_ms` after `start`, or `None` for no
    /// deadline.
    fn after(start: Instant, timeout_ms: u64) -> Option<Self> {
        if timeout_ms == NO_TIMEOUT_MS {
            return None;
        }
        // A deadline past the range of `Instant` is no deadline in practice.
        let at = start.checked_add(Duration::from_millis(timeout_ms))?;
        Some(Self {
            timer: Box::pin(sleep_until(at)),
            timeout_ms,
        })
    }

    /// Return the error of the request `id`, which passed this deadline.
    fn error(&self, id: &RequestId) -> Error {
        tracing::warn!("Request {id} timed out after {}ms", self.timeout_ms);
        Error::Timeout {
            request_id: Some(id.to_string()),
            timeout_ms: self.timeout_ms,
        }
    }
}

/// A request in flight, from [`Client::request`](crate::Client::request).
///
/// It is the future of the decoded response. Dropping it before the response
/// arrives cancels the request.
#[must_use = "dropping a pending request cancels it"]
pub struct PendingRequest<T> {
    /// The pending slot of the request.
    slot: Slot,
    /// Receives the outcome of the request.
    outcome: oneshot::Receiver<Outcome>,
    /// The deadline of the request, or `None` without one.
    deadline: Option<Deadline>,
    /// The method of the request.
    method: String,
    /// Whether the sender accepts a task as the result.
    accepts_task: bool,
    /// Decodes the response, given the method and `accepts_task`.
    decode: fn(&str, bool, JSONRPCResponse) -> Result<T>,
}

impl<T> PendingRequest<T> {
    /// Return the JSON-RPC ID of the request.
    pub fn id(&self) -> &RequestId {
        &self.slot.id
    }

    /// Wait for the response without a deadline from now on.
    pub(crate) fn without_deadline(mut self) -> Self {
        self.deadline = None;
        self
    }
}

impl<T> fmt::Debug for PendingRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingRequest")
            .field("id", &self.slot.id)
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

impl<T> Future for PendingRequest<T> {
    type Output = Result<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        if let Poll::Ready(outcome) = Pin::new(&mut this.outcome).poll(cx) {
            // The end of the connection drops the sender.
            let response = outcome.unwrap_or(Err(Error::ConnectionClosed))?;
            return Poll::Ready((this.decode)(&this.method, this.accepts_task, response));
        }
        if let Some(deadline) = &mut this.deadline
            && deadline.timer.as_mut().poll(cx).is_ready()
        {
            this.slot.release();
            return Poll::Ready(Err(deadline.error(&this.slot.id)));
        }
        Poll::Pending
    }
}

/// A request that has its ID, its pending slot and its deadline, but is not
/// sent yet. The caller can thus route the messages that answer it first.
pub struct UnsentRequest<T> {
    /// The method and params.
    body: Request,
    /// The rest of the request.
    pending: PendingRequest<T>,
}

impl<T> UnsentRequest<T> {
    /// Return the JSON-RPC ID of the request.
    pub fn id(&self) -> &RequestId {
        self.pending.id()
    }

    /// Send the request. The deadline, or the end of the connection, ends a
    /// send that the transport blocks. A request whose connection has ended is
    /// not sent, also when the client has connected again.
    pub async fn send(self) -> Result<PendingRequest<T>> {
        let Self { body, mut pending } = self;
        let id = pending.id().clone();
        tracing::debug!("Sending request with ID: {id} method: {}", body.method);
        let handler = pending.slot.handler.clone();
        let send = handler.send_message(JSONRPCMessage::Request(JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: id.clone(),
            request: body,
        }));
        let deadline = &mut pending.deadline;
        let expired = async {
            match deadline {
                Some(deadline) => {
                    deadline.timer.as_mut().await;
                    deadline.error(&id)
                }
                None => future::pending().await,
            }
        };
        let sent = tokio::select! {
            biased;
            outcome = &mut pending.outcome => {
                let response = outcome.unwrap_or(Err(Error::ConnectionClosed))?;
                // The peer answered before it read the whole request.
                let (sender, outcome) = oneshot::channel();
                sender.send(Ok(response)).ok();
                pending.outcome = outcome;
                return Ok(pending);
            }
            sent = send => sent,
            error = expired => return Err(error),
        };
        if let Err(error) = sent {
            // The transport failed, so the peer has no request to cancel.
            pending.slot.cancel = None;
            return Err(error);
        }
        Ok(pending)
    }
}

/// Common request/response handling functionality shared between Client and
/// ServerCtx.
///
/// The `RequestHandler` is responsible for:
/// - Correlating outgoing requests with incoming responses via request IDs
/// - Enforcing request timeouts to prevent resource leaks
/// - Supporting request cancellation
/// - Cleaning up stale pending requests
#[derive(Clone)]
pub struct RequestHandler {
    /// Shared mutable state for outbound requests and inbound responses.
    inner: Arc<RequestHandlerInner>,
    /// The stream of the legacy request whose handler sends the requests, in
    /// place of the transport.
    stream: Option<RequestStream>,
}

/// Shared request-handler state stored behind [`RequestHandler`].
struct RequestHandlerInner {
    /// Transport sink for sending messages.
    transport_tx: StdMutex<Option<TransportSink>>,
    /// Pending requests waiting for responses, keyed by request ID.
    pending_requests: DashMap<RequestId, oneshot::Sender<Outcome>>,
    /// Next request ID counter.
    next_request_id: AtomicU64,
    /// Prefix for request IDs (e.g., "req" for client, "srv-req" for server).
    id_prefix: String,
    /// Request timeout in milliseconds.
    timeout_ms: AtomicU64,
    /// Connection control queue for notices about abandoned requests.
    cancellations: StdMutex<Option<CancelSender>>,
    /// Tracks whether the current transport is shutting down.
    shutting_down: AtomicBool,
    /// The protocol fields of a modern connection, added to each request.
    /// `None` on a legacy connection.
    modern: StdMutex<Option<ModernMeta>>,
}

impl RequestHandler {
    /// Create a new RequestHandler with default timeout.
    pub fn new(transport_tx: Option<TransportSink>, id_prefix: String) -> Self {
        Self {
            inner: Arc::new(RequestHandlerInner {
                transport_tx: StdMutex::new(transport_tx),
                pending_requests: DashMap::new(),
                next_request_id: AtomicU64::new(1),
                id_prefix,
                timeout_ms: AtomicU64::new(DEFAULT_TIMEOUT_MS),
                cancellations: StdMutex::new(None),
                shutting_down: AtomicBool::new(false),
                modern: StdMutex::new(None),
            }),
            stream: None,
        }
    }

    /// Return a handler with the same state whose requests go to `stream`.
    pub(crate) fn through(&self, stream: RequestStream) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            stream: Some(stream),
        }
    }

    /// Make this a modern connection whose requests carry `meta`, or a legacy
    /// connection for `None`.
    pub(crate) fn set_modern(&self, meta: Option<ModernMeta>) {
        *self.inner.modern.lock().expect("modern meta lock") = meta;
    }

    /// Return whether the connection is modern.
    pub(crate) fn is_modern(&self) -> bool {
        self.inner
            .modern
            .lock()
            .expect("modern meta lock")
            .is_some()
    }

    /// Return the protocol fields of a modern connection.
    pub(crate) fn modern(&self) -> Option<ModernMeta> {
        self.inner.modern.lock().expect("modern meta lock").clone()
    }

    /// Set the default log level of the requests of a modern connection.
    pub(crate) fn set_modern_log_level(&self, level: LoggingLevel) {
        if let Some(meta) = &mut *self.inner.modern.lock().expect("modern meta lock") {
            meta.log_level = Some(level);
        }
    }

    /// Set the transport sink (used when connecting).
    pub fn set_transport(&self, transport_tx: TransportSink) {
        if let Ok(mut lock) = self.inner.transport_tx.lock() {
            *lock = Some(transport_tx);
        }
        self.inner.shutting_down.store(false, Ordering::Release);
    }

    /// Set the connection control queue for abandoned-request notices.
    pub(crate) fn set_cancellations(&self, cancellations: Option<CancelSender>) {
        if let Ok(mut lock) = self.inner.cancellations.lock() {
            *lock = cancellations;
        }
    }

    /// Set the default request timeout in milliseconds for this connection.
    ///
    /// Affects every request issued through this handler and its clones.
    pub fn set_timeout(&self, timeout_ms: u64) {
        self.inner.timeout_ms.store(timeout_ms, Ordering::Relaxed);
    }

    /// Return the default request timeout, or `None` for no deadline.
    pub(crate) fn timeout(&self) -> Option<Duration> {
        match self.inner.timeout_ms.load(Ordering::Relaxed) {
            0 => None,
            millis => Some(Duration::from_millis(millis)),
        }
    }

    /// Shut down the current transport and wake any pending requests
    /// immediately.
    pub fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::Release);
        if let Ok(mut lock) = self.inner.transport_tx.lock() {
            *lock = None;
        }
        self.set_cancellations(None);
        self.inner.pending_requests.clear();
    }

    /// Returns whether the handler has an active transport.
    pub(crate) fn is_connected(&self) -> bool {
        let has_transport = self
            .inner
            .transport_tx
            .lock()
            .is_ok_and(|transport| transport.is_some());
        has_transport && !self.inner.shutting_down.load(Ordering::Acquire)
    }

    /// Send a request and wait for its response, with `timeout` as its
    /// deadline, or the default deadline of the connection for `None`.
    pub async fn request<Req, Res>(&self, request: &Req, timeout: Option<Duration>) -> Result<Res>
    where
        Req: serde::Serialize + RequestMethod,
        Res: DeserializeOwned,
    {
        self.prepare(request, timeout)?.send().await?.await
    }

    /// Prepare a typed request, with `timeout` as its deadline, or the default
    /// deadline of the connection for `None`.
    pub fn prepare<Req, Res>(
        &self,
        request: &Req,
        timeout: Option<Duration>,
    ) -> Result<UnsentRequest<Res>>
    where
        Req: serde::Serialize + RequestMethod,
        Res: DeserializeOwned,
    {
        Ok(self.prepare_with(request_body(request)?, timeout, Self::decode_response))
    }

    /// Prepare a request that returns its raw response.
    pub fn prepare_raw(
        &self,
        body: Request,
        timeout: Option<Duration>,
    ) -> UnsentRequest<JSONRPCResponse> {
        self.prepare_with(body, timeout, |_, _, response| Ok(response))
    }

    /// Reserve the ID and the pending slot of a request, and start its
    /// deadline. A request on a modern connection gets the protocol fields.
    fn prepare_with<T>(
        &self,
        mut body: Request,
        timeout: Option<Duration>,
        decode: fn(&str, bool, JSONRPCResponse) -> Result<T>,
    ) -> UnsentRequest<T> {
        let modern = self.modern();
        if let Some(modern) = &modern {
            let params = body.params.get_or_insert_with(RequestParams::default);
            modern.apply(params._meta.get_or_insert_with(RequestMeta::default));
        }
        let timeout_ms = timeout.map_or_else(
            || self.inner.timeout_ms.load(Ordering::Relaxed),
            timeout_millis,
        );
        let started = Instant::now();
        let id = self.next_request_id();
        let (sender, outcome) = oneshot::channel();
        self.inner.pending_requests.insert(id.clone(), sender);
        let pending = PendingRequest {
            slot: Slot {
                handler: self.clone(),
                id,
                cancel: self
                    .inner
                    .cancellations
                    .lock()
                    .expect("cancellation queue lock")
                    .clone(),
            },
            outcome,
            deadline: Deadline::after(started, timeout_ms),
            method: body.method.clone(),
            accepts_task: modern.is_some_and(|modern| {
                modern
                    .client_capabilities
                    .supports_extension(TASKS_EXTENSION)
            }),
            decode,
        };
        UnsentRequest { body, pending }
    }

    /// Send a message through the transport.
    pub async fn send_message(&self, message: JSONRPCMessage) -> Result<()> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err(Error::ConnectionClosed);
        }
        if let Some(stream) = &self.stream {
            stream.send(message);
            return Ok(());
        }

        // Lock the transport option
        let transport = {
            let lock = self
                .inner
                .transport_tx
                .lock()
                .map_err(|_| Error::InternalError("Failed to lock transport".into()))?;
            lock.clone()
        };

        if let Some(transport_tx) = transport {
            let mut tx = transport_tx.lock().await;
            send_through(&mut tx, message).await
        } else {
            Err(Error::Transport("Not connected".to_string()))
        }
    }

    /// Generate the next request ID.
    pub(crate) fn next_request_id(&self) -> RequestId {
        let id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed);
        RequestId::String(format!("{}-{}", self.inner.id_prefix, id))
    }

    /// Decode a response payload into the expected result type, as a client
    /// receives it. `accepts_task` tells whether the sender of the request
    /// declared the Tasks extension.
    pub(crate) fn decode_response<Res>(
        method: &str,
        accepts_task: bool,
        response: JSONRPCResponse,
    ) -> Result<Res>
    where
        Res: DeserializeOwned,
    {
        match response {
            JSONRPCResponse::Result(response) => {
                let mut result_value = response.result.other;
                if let Some(meta) = response.result._meta {
                    result_value.insert("_meta".to_string(), serde_json::Value::Object(meta));
                }
                // `resultType` belongs to the envelope of the result, except
                // for a task and an input-required result, which carry it.
                let result_value = serde_json::Value::Object(result_value);
                let result_type = ResultType::of(&result_value).map_err(|error| {
                    Error::Protocol(format!(
                        "invalid resultType in the result of {method}: {error}"
                    ))
                })?;
                let result_value = match result_type {
                    ResultType::Complete => {
                        let mut result_value = result_value;
                        if let Some(object) = result_value.as_object_mut() {
                            object.remove("resultType");
                        }
                        result_value
                    }
                    ResultType::InputRequired => {
                        let input: InputRequiredResult = serde_json::from_value(result_value)
                            .map_err(|e| {
                                Error::Protocol(format!("Invalid input-required result: {e}"))
                            })?;
                        return Err(Error::InputRequired(Box::new(input)));
                    }
                    ResultType::Task if accepts_task && method == "tools/call" => result_value,
                    ResultType::Task => {
                        return Err(Error::Protocol(format!(
                            "the peer answered {method} with a task, which this request does \
                             not accept"
                        )));
                    }
                };
                serde_json::from_value(result_value)
                    .map_err(|e| Error::Protocol(format!("Failed to deserialize response: {e}")))
            }
            JSONRPCResponse::Error(error) => Err(error_from_response(method, error.error)),
        }
    }

    /// Handle a response from the remote side.
    ///
    /// This method handles both string and numeric request IDs.
    pub async fn handle_response(&self, response: JSONRPCResponse) {
        let Some(id) = Self::response_id(&response) else {
            tracing::warn!("Received error response without ID");
            return;
        };

        tracing::debug!(
            "Handling response for ID: {}, pending requests: {}",
            id,
            self.inner.pending_requests.len()
        );

        self.settle(&id, Ok(response));
    }

    /// Fail the request that `response` answers with a local error of the
    /// transport.
    pub(crate) fn handle_failure(&self, response: &JSONRPCResponse, error: Error) {
        match Self::response_id(response) {
            Some(id) => self.settle(&id, Err(error)),
            None => tracing::warn!("The transport failed no known request: {error}"),
        }
    }

    /// End the request `id`, which the peer cancelled and will not answer.
    pub(crate) fn handle_cancelled(&self, id: &RequestId) {
        self.settle(
            id,
            Err(Error::Cancelled {
                request_id: id.to_string(),
            }),
        );
    }

    /// Extract the request ID key from a JSON-RPC response.
    pub(crate) fn response_id(response: &JSONRPCResponse) -> Option<RequestId> {
        match response {
            JSONRPCResponse::Result(result) => Some(result.id.clone()),
            JSONRPCResponse::Error(error) => error.id.clone(),
        }
    }

    /// Settle a pending request. An outcome for a request that has settled, or
    /// that the caller abandoned, is late and has no receiver.
    fn settle(&self, id: &RequestId, outcome: Outcome) {
        match self.inner.pending_requests.remove(id) {
            Some((_, sender)) => drop(sender.send(outcome)),
            None => tracing::debug!("No pending request with ID {id} for a response"),
        }
    }
}

/// Map a JSON-RPC error object from the peer to the crate error type.
pub fn error_from_response(method: &str, error: ErrorObject) -> Error {
    let uri = error
        .data
        .as_ref()
        .and_then(|data| data.get("uri"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    match error.code {
        METHOD_NOT_FOUND => Error::MethodNotFound(error.message),
        legacy::RESOURCE_NOT_FOUND => Error::ResourceNotFound {
            uri: uri.unwrap_or_default(),
        },
        INVALID_PARAMS => match uri {
            Some(uri) if method == "resources/read" => Error::ResourceNotFound { uri },
            _ => Error::InvalidParams(format!("{}: {}", method, error.message)),
        },
        UNSUPPORTED_PROTOCOL_VERSION => {
            // Without its data, the error still says that the peer refuses
            // the version, and names none that it supports.
            let data = error
                .data
                .and_then(|data| {
                    serde_json::from_value::<UnsupportedProtocolVersionData>(data).ok()
                })
                .unwrap_or_default();
            Error::UnsupportedProtocolVersion {
                supported: data.supported,
                requested: data.requested,
            }
        }
        MISSING_REQUIRED_CLIENT_CAPABILITY => Error::MissingClientCapability(Box::new(
            error
                .data
                .and_then(|data| serde_json::from_value::<MissingClientCapabilityData>(data).ok())
                .map(|data| data.required_capabilities)
                .unwrap_or_default(),
        )),
        HEADER_MISMATCH => Error::HeaderMismatch(error.message),
        _ => Error::Response(Box::new(error)),
    }
}

/// Build the method and params of a JSON-RPC request from a typed request.
pub fn request_body<Req>(request: &Req) -> Result<Request>
where
    Req: serde::Serialize + RequestMethod,
{
    let mut params_obj = match serde_json::to_value(request)? {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    params_obj.remove("method");
    Ok(Request {
        method: request.method().to_string(),
        params: request_params(params_obj),
    })
}

/// Trait for types that can provide a method name for requests.
pub trait RequestMethod {
    /// Return the JSON-RPC method name for this request type.
    fn method(&self) -> &'static str;
}

impl RequestMethod for ClientRequest {
    fn method(&self) -> &'static str {
        self.method()
    }
}

impl RequestMethod for ServerRequest {
    fn method(&self) -> &'static str {
        self.method()
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use tokio::{
        io::{DuplexStream, duplex},
        time::timeout,
    };

    use super::*;
    use crate::{
        AuthChallenge,
        jsonrpc::error_object,
        schema::{Era, ErrorObject, JSONRPCErrorResponse, JSONRPCResult, JSONRPCResultResponse},
        transport::{StreamTransport, TestTransport, Transport},
    };

    #[test]
    fn a_short_deadline_keeps_a_deadline() {
        assert_eq!(timeout_millis(Duration::ZERO), NO_TIMEOUT_MS);
        assert_eq!(timeout_millis(Duration::from_micros(500)), 1);
        assert_eq!(timeout_millis(Duration::from_millis(1500)), 1500);
    }

    #[tokio::test]
    async fn a_deadline_past_the_range_of_an_instant_is_no_deadline() {
        let (handler, _peer) = handler_over(64 * 1024);
        let pending = handler
            .prepare_raw(large_request(), Some(Duration::MAX))
            .send()
            .await
            .expect("the request is sent");
        assert!(timeout(Duration::from_millis(10), pending).await.is_err());
    }

    #[test]
    fn test_request_id_display() {
        let string_id = RequestId::String("abc".to_string());
        assert_eq!(format!("{string_id}"), "abc");

        let num_id = RequestId::Number(123);
        assert_eq!(format!("{num_id}"), "123");
    }

    /// Create a request handler over a transport with a buffer of `buffer`
    /// bytes, and return the other end of the transport, which never reads.
    fn handler_over(buffer: usize) -> (RequestHandler, DuplexStream) {
        let (local, peer) = duplex(buffer);
        let stream = Box::new(StreamTransport::new(local))
            .framed()
            .expect("framed transport");
        let (sink, _stream) = stream.split();
        let handler = RequestHandler::new(Some(Arc::new(TokioMutex::new(sink))), "test".into());
        (handler, peer)
    }

    #[tokio::test]
    async fn a_request_over_the_frame_limit_fails_alone() {
        let (local, _peer) = TestTransport::create_pair_with_limit(512);
        let (sink, _stream) = local.framed().expect("a stream").split();
        let sink = Arc::new(TokioMutex::new(sink));
        let handler = RequestHandler::new(Some(Arc::clone(&sink)), "test".into());
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        handler.set_cancellations(Some(cancel_tx));
        let small = || Request {
            method: "test/small".into(),
            params: None,
        };

        let refused = handler.prepare_raw(large_request(), None).send().await;
        assert!(
            matches!(refused, Err(Error::InvalidMessageFormat { .. })),
            "{refused:?}"
        );
        assert!(handler.inner.pending_requests.is_empty());
        assert!(cancel_rx.try_recv().is_err(), "the peer has no request");
        let sent = handler.prepare_raw(small(), None).send().await;
        sent.map(drop).expect("the next request is sent");

        // A sender that stops waiting for a blocked transport leaves its
        // message in the sink, and the next send finds it there.
        let large = JSONRPCMessage::Request(JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: RequestId::Number(1),
            request: large_request(),
        });
        let mut abandoned = sink.lock().await;
        abandoned.start_send_unpin(large).expect("the sink is free");
        drop(abandoned);
        let sent = handler.prepare_raw(small(), None).send().await;
        sent.map(drop).expect("the next request is sent");
    }

    /// A request body larger than the transport buffer of a blocked handler.
    fn large_request() -> Request {
        let mut params = serde_json::Map::new();
        params.insert("data".into(), serde_json::json!("x".repeat(1024)));
        Request {
            method: "test/large".into(),
            params: request_params(params),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_send_ends_at_the_deadline_and_cancels_the_request() {
        let (handler, _peer) = handler_over(16);
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        handler.set_cancellations(Some(cancel_tx));

        let result = timeout(
            Duration::from_secs(60),
            handler
                .prepare_raw(large_request(), Some(Duration::from_secs(1)))
                .send(),
        )
        .await
        .expect("the deadline ends the send");

        assert!(
            matches!(result, Err(Error::Timeout { request_id: Some(ref id), timeout_ms: 1000 }) if id == "test-1"),
            "Expected timeout error, got {result:?}"
        );
        assert!(handler.inner.pending_requests.is_empty());
        assert_eq!(
            cancel_rx.try_recv().expect("a cancellation notice"),
            RequestId::String("test-1".into())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_dropped_during_its_send_releases_its_slot_and_cancels() {
        let (handler, _peer) = handler_over(16);
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        handler.set_cancellations(Some(cancel_tx));

        let send = handler
            .prepare_raw(large_request(), Some(Duration::from_secs(60)))
            .send();
        // The caller stops waiting while the send is blocked.
        assert!(timeout(Duration::from_secs(1), send).await.is_err());

        assert!(handler.inner.pending_requests.is_empty());
        assert_eq!(
            cancel_rx.try_recv().expect("a cancellation notice"),
            RequestId::String("test-1".into())
        );
    }

    #[tokio::test]
    async fn a_request_does_not_outlive_its_connection() {
        let (handler, _peer) = handler_over(64 * 1024);
        let next = || {
            handler_over(64 * 1024)
                .0
                .inner
                .transport_tx
                .lock()
                .unwrap()
                .clone()
        };
        let prepared = handler.prepare_raw(large_request(), None);
        handler.shutdown();
        handler.set_transport(next().expect("a transport"));
        // The handler has a new connection, which gets nothing of the old one.
        let error = prepared.send().await.expect_err("the connection ended");
        assert!(matches!(error, Error::ConnectionClosed), "{error:?}");
        assert!(handler.is_connected());
    }

    #[tokio::test]
    async fn a_dropped_pending_request_releases_its_slot_and_cancels() {
        let (handler, _peer) = handler_over(64 * 1024);
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        handler.set_cancellations(Some(cancel_tx));
        let pending = handler
            .prepare_raw(large_request(), None)
            .send()
            .await
            .expect("the request is sent");
        let id = pending.id().clone();
        assert_eq!(handler.inner.pending_requests.len(), 1);

        drop(pending);

        assert!(handler.inner.pending_requests.is_empty());
        assert_eq!(cancel_rx.try_recv().expect("a cancellation notice"), id);
    }

    #[tokio::test]
    async fn an_answered_request_sends_no_cancellation() {
        let (handler, _peer) = handler_over(64 * 1024);
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        handler.set_cancellations(Some(cancel_tx));
        let pending = handler
            .prepare_raw(large_request(), None)
            .send()
            .await
            .expect("the request is sent");
        let id = pending.id().clone();

        handler
            .handle_response(JSONRPCResponse::Result(JSONRPCResultResponse {
                jsonrpc: JSONRPC_VERSION.to_string(),
                id: id.clone(),
                result: JSONRPCResult {
                    _meta: None,
                    other: serde_json::Map::new(),
                },
            }))
            .await;
        pending.await.expect("the response");

        assert!(handler.inner.pending_requests.is_empty());
        assert!(cancel_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_delivered_unpolled_response_sends_no_cancellation_when_dropped() {
        let (handler, _peer) = handler_over(64 * 1024);
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        handler.set_cancellations(Some(cancel_tx));
        let pending = handler
            .prepare_raw(large_request(), None)
            .send()
            .await
            .expect("the request is sent");
        let id = pending.id().clone();

        handler
            .handle_response(JSONRPCResponse::Result(JSONRPCResultResponse {
                jsonrpc: JSONRPC_VERSION.to_string(),
                id,
                result: JSONRPCResult {
                    _meta: None,
                    other: serde_json::Map::new(),
                },
            }))
            .await;
        drop(pending);

        assert!(handler.inner.pending_requests.is_empty());
        assert!(cancel_rx.try_recv().is_err());
    }

    #[test]
    fn a_peer_cannot_make_an_authorization_failure() {
        let response = JSONRPCResponse::Error(JSONRPCErrorResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(RequestId::String("1".to_string())),
            error: ErrorObject {
                code: -32010,
                message: "a server-defined error".to_string(),
                data: None,
            },
        });

        let error =
            RequestHandler::decode_response::<serde_json::Value>("tools/call", false, response)
                .expect_err("a JSON-RPC error");

        assert!(matches!(error, Error::Response(_)), "got {error:?}");
    }

    #[test]
    fn an_application_error_keeps_its_code_and_data() {
        let busy = ErrorObject {
            code: -32050,
            message: "busy".to_owned(),
            data: Some(serde_json::json!({"retryMs": 5})),
        };
        for era in [Era::Legacy, Era::Modern] {
            let error = error_from_response("x/run", busy.clone());
            assert_eq!(error.to_string(), "JSON-RPC error -32050: busy");
            let relayed = error_object(era, &error);
            assert_eq!(
                serde_json::to_value(relayed).unwrap(),
                serde_json::to_value(&busy).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn a_transport_failure_reaches_the_caller_unchanged() {
        let (handler, _peer) = handler_over(64 * 1024);
        let pending = handler
            .prepare_raw(large_request(), None)
            .send()
            .await
            .expect("the request is sent");
        let id = pending.id().clone();
        let challenge = AuthChallenge {
            error: Some("insufficient_scope".to_owned()),
            scopes: vec!["files:write".to_owned()],
            resource_metadata: None,
        };

        handler.handle_failure(
            &JSONRPCResponse::Error(JSONRPCErrorResponse {
                jsonrpc: JSONRPC_VERSION.to_string(),
                id: Some(id),
                error: ErrorObject {
                    code: -32603,
                    message: "synthetic".to_string(),
                    data: None,
                },
            }),
            Error::AuthorizationFailed {
                message: "HTTP 403 Forbidden".to_owned(),
                challenge: Some(Box::new(challenge.clone())),
            },
        );

        let error = pending.await.expect_err("the transport failed the request");
        assert!(
            matches!(&error, Error::AuthorizationFailed { challenge: Some(got), .. } if **got == challenge),
            "got {error:?}"
        );
    }

    /// Decode a result of `method` with the members `result`.
    fn decode(
        method: &str,
        accepts_task: bool,
        result: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let response = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": result
        }))
        .unwrap();
        RequestHandler::decode_response(method, accepts_task, response)
    }

    #[test]
    fn a_result_type_that_the_request_cannot_have_is_a_protocol_error() {
        use serde_json::json;

        for (method, accepts_task, result) in [
            ("tools/call", true, json!({"resultType": 1})),
            ("tools/call", true, json!({"resultType": "vendor"})),
            ("tools/call", false, json!({"resultType": "task"})),
            ("prompts/get", true, json!({"resultType": "task"})),
        ] {
            let error = decode(method, accepts_task, &result).unwrap_err();
            assert!(matches!(error, Error::Protocol(_)), "{result}: {error:?}");
        }
        decode("tools/call", true, &json!({"resultType": "task"})).unwrap();
        // An older peer sends no type for a complete result.
        assert_eq!(
            decode("tools/list", false, &json!({"tools": []})).unwrap(),
            json!({"tools": []})
        );
    }
}
