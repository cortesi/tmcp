//! Request/response routing and tracking.
//!
//! This module provides the [`RequestHandler`] which correlates outgoing
//! requests with incoming responses, handles timeouts, and supports
//! cancellation.

use std::{
    future::Future,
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
    time::{Instant, timeout_at},
};

use crate::{
    Error, Result,
    jsonrpc::request_params,
    schema::{
        ClientCapabilities, ClientRequest, ErrorObject, HEADER_MISMATCH, INVALID_PARAMS,
        Implementation, InputRequiredResult, JSONRPC_VERSION, JSONRPCMessage, JSONRPCNotification,
        JSONRPCRequest, JSONRPCResponse, LoggingLevel, METHOD_NOT_FOUND,
        MISSING_REQUIRED_CLIENT_CAPABILITY, MissingClientCapabilityData, Notification,
        NotificationParams, ProtocolVersion, Request, RequestId, RequestMeta, RequestParams,
        ResultType, ServerRequest, TASKS_EXTENSION, UNSUPPORTED_PROTOCOL_VERSION,
        UnsupportedProtocolVersionData, legacy,
    },
    transport::TransportStream,
};

/// Default request timeout in milliseconds (30 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Timeout value that disables the deadline and waits for the peer or the
/// transport.
pub const NO_TIMEOUT_MS: u64 = 0;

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

/// Metadata for a pending request.
struct PendingRequest {
    /// Channel to send the response back to the caller.
    response_tx: oneshot::Sender<Result<JSONRPCResponse>>,
}

/// A typed response future for an outbound JSON-RPC request.
///
/// The deadline of the request started before its send. A first poll after
/// the deadline returns a response that has arrived, or fails with
/// [`Error::Timeout`] at once. When the future drops before the response
/// arrives, the request releases its pending slot.
pub struct Pending<Res> {
    /// Future waiting for and decoding the response. It owns the request.
    inner: Pin<Box<dyn Future<Output = Result<Res>> + Send + 'static>>,
}

impl<Res> Future for Pending<Res> {
    type Output = Result<Res>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.inner.as_mut().poll(cx)
    }
}

/// One outbound request, from before its send until its response.
///
/// The request owns its pending slot, its absolute deadline, and its
/// cancellation notice through the send and the wait. A request that drops
/// before it settles, because the caller dropped it or its deadline passed,
/// releases its slot and sends its cancellation notice.
struct OutboundRequest {
    /// Shared handler that owns the pending slot.
    handler: RequestHandler,
    /// The ID of the request.
    id: RequestId,
    /// The deadline and its length in milliseconds, or `None` without a
    /// deadline.
    deadline: Option<(Instant, u64)>,
    /// Where to send the cancellation notice, or `None` when the request has
    /// no notice or has settled.
    cancel: Option<CancelSender>,
}

impl OutboundRequest {
    /// Store the pending slot of a new request and start its deadline.
    fn start(
        handler: &RequestHandler,
        timeout_ms: u64,
        cancel: Option<CancelSender>,
    ) -> (Self, oneshot::Receiver<Result<JSONRPCResponse>>) {
        let id = handler.next_request_id();
        let (response_tx, response_rx) = oneshot::channel();
        handler
            .inner
            .pending_requests
            .insert(id.clone(), PendingRequest { response_tx });
        tracing::debug!(
            "Stored pending request with ID: {}, total pending: {}",
            id,
            handler.inner.pending_requests.len()
        );
        // A deadline past the range of `Instant` is no deadline in practice.
        let deadline = (timeout_ms != NO_TIMEOUT_MS)
            .then(|| Instant::now().checked_add(Duration::from_millis(timeout_ms)))
            .flatten()
            .map(|deadline| (deadline, timeout_ms));
        let request = Self {
            handler: handler.clone(),
            id,
            deadline,
            cancel,
        };
        (request, response_rx)
    }

    /// Run `future` until the deadline of the request.
    async fn before_deadline<T>(&self, future: impl Future<Output = T>) -> Result<T> {
        // Without a deadline, the caller accepts an unbounded wait, such as a
        // tool that blocks on a human decision. Transport shutdown still wakes
        // the pending request.
        let Some((deadline, timeout_ms)) = self.deadline else {
            return Ok(future.await);
        };
        timeout_at(deadline, future).await.map_err(|_| {
            tracing::warn!("Request {} timed out after {}ms", self.id, timeout_ms);
            Error::Timeout {
                request_id: self.id.to_string(),
                timeout_ms,
            }
        })
    }

    /// Send the request over the transport before its deadline.
    async fn send(&mut self, request: Request) -> Result<()> {
        tracing::info!(
            "Sending request with ID: {} method: {}",
            self.id,
            request.method
        );
        let message = JSONRPCMessage::Request(JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: self.id.clone(),
            request,
        });
        let sent = self
            .before_deadline(self.handler.send_message(message))
            .await?;
        if sent.is_err() {
            // The transport failed, so the peer has no request to cancel.
            self.cancel = None;
        }
        sent
    }

    /// Wait for the response until the deadline.
    async fn response(
        mut self,
        response_rx: oneshot::Receiver<Result<JSONRPCResponse>>,
    ) -> Result<JSONRPCResponse> {
        let received = self.before_deadline(response_rx).await?;
        self.cancel = None;
        received.unwrap_or_else(|_recv_error| {
            Err(
                if self.handler.inner.shutting_down.load(Ordering::Acquire) {
                    Error::ConnectionClosed
                } else {
                    Error::Protocol("Response channel closed unexpectedly".to_string())
                },
            )
        })
    }
}

impl Drop for OutboundRequest {
    fn drop(&mut self) {
        // Response dispatch removes the slot before it delivers the response.
        // Only a request that still owned its unresolved slot was abandoned.
        if self
            .handler
            .inner
            .pending_requests
            .remove(&self.id)
            .is_none()
        {
            return;
        }
        let Some(cancel) = self.cancel.take() else {
            return;
        };
        // The request of a closed connection needs no notice.
        if self.handler.inner.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if cancel.send(self.id.clone()).is_err() {
            tracing::debug!(
                "The connection closed before the cancellation of request {}",
                self.id
            );
        }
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
}

/// Shared request-handler state stored behind [`RequestHandler`].
struct RequestHandlerInner {
    /// Transport sink for sending messages.
    transport_tx: StdMutex<Option<TransportSink>>,
    /// Pending requests waiting for responses, keyed by request ID.
    pending_requests: DashMap<RequestId, PendingRequest>,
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
        }
    }

    /// Make this a modern connection whose requests carry `meta`, or a legacy
    /// connection for `None`.
    pub(crate) fn set_modern(&self, meta: Option<ModernMeta>) {
        *self.inner.modern.lock().expect("modern meta lock") = meta;
    }

    /// Return the protocol fields of a modern connection.
    pub(crate) fn modern(&self) -> Option<ModernMeta> {
        self.inner.modern.lock().expect("modern meta lock").clone()
    }

    /// Set the default log level of the requests of a modern connection.
    /// Returns whether the connection is modern.
    pub(crate) fn set_modern_log_level(&self, level: LoggingLevel) -> bool {
        let mut modern = self.inner.modern.lock().expect("modern meta lock");
        match modern.as_mut() {
            Some(meta) => {
                meta.log_level = Some(level);
                true
            }
            None => false,
        }
    }

    /// Add the protocol fields of a modern connection to a request body.
    fn apply_modern(&self, request: &mut Request) {
        let Some(modern) = self.modern() else {
            return;
        };
        let params = request.params.get_or_insert_with(RequestParams::default);
        modern.apply(params._meta.get_or_insert_with(RequestMeta::default));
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

    /// Send a request and wait for response with timeout and cancellation
    /// support.
    pub async fn request<Req, Res>(&self, request: Req) -> Result<Res>
    where
        Req: serde::Serialize + RequestMethod,
        Res: DeserializeOwned + Send + 'static,
    {
        let (_, pending) = self.request_pending(request).await?;
        pending.await
    }

    /// Send a request with a per-request timeout and wait for the response.
    pub async fn request_with_timeout<Req, Res>(
        &self,
        request: Req,
        timeout: Duration,
    ) -> Result<Res>
    where
        Req: serde::Serialize + RequestMethod,
        Res: DeserializeOwned + Send + 'static,
    {
        let (_, pending) = self
            .request_pending_with_timeout(request, Some(timeout))
            .await?;
        pending.await
    }

    /// Send a request and return its id plus a typed response future.
    pub async fn request_pending<Req, Res>(&self, request: Req) -> Result<(RequestId, Pending<Res>)>
    where
        Req: serde::Serialize + RequestMethod,
        Res: DeserializeOwned + Send + 'static,
    {
        self.request_pending_with_timeout(request, None).await
    }

    /// Send a request, optionally overriding the connection's default timeout
    /// for this request only.
    pub async fn request_pending_with_timeout<Req, Res>(
        &self,
        request: Req,
        timeout_override: Option<Duration>,
    ) -> Result<(RequestId, Pending<Res>)>
    where
        Req: serde::Serialize + RequestMethod,
        Res: DeserializeOwned + Send + 'static,
    {
        let mut request = request_body(&request)?;
        self.apply_modern(&mut request);
        let method = request.method.clone();
        let accepts_task = self.modern().is_some_and(|modern| {
            modern
                .client_capabilities
                .supports_extension(TASKS_EXTENSION)
        });
        let cancellations = self
            .inner
            .cancellations
            .lock()
            .ok()
            .and_then(|sender| sender.clone());
        self.send_pending(request, timeout_override, cancellations, move |response| {
            Self::decode_response(&method, accepts_task, response)
        })
        .await
    }

    /// Send a request of a client that stays open, without a deadline, and
    /// call `before_send` with its ID before the send. Dropping the pending
    /// response cancels the request.
    pub(crate) async fn request_open<B>(
        &self,
        request: &ClientRequest,
        before_send: B,
    ) -> Result<(RequestId, Pending<JSONRPCResponse>)>
    where
        B: FnOnce(&RequestId),
    {
        let mut request = request_body(request)?;
        self.apply_modern(&mut request);
        let cancellations = self
            .inner
            .cancellations
            .lock()
            .ok()
            .and_then(|sender| sender.clone());
        self.send_pending_with(
            request,
            Some(Duration::ZERO),
            cancellations,
            Ok,
            before_send,
        )
        .await
    }

    /// Send a custom request body of a client, with the protocol fields of a
    /// modern connection, and return its id plus a future of the raw
    /// response.
    pub(crate) async fn request_custom_pending(
        &self,
        mut request: Request,
        timeout_override: Option<Duration>,
    ) -> Result<(RequestId, Pending<JSONRPCResponse>)> {
        self.apply_modern(&mut request);
        let cancellations = self
            .inner
            .cancellations
            .lock()
            .ok()
            .and_then(|sender| sender.clone());
        self.send_pending(request, timeout_override, cancellations, Ok)
            .await
    }

    /// Send a request body, optionally overriding the connection's default
    /// timeout, and return its id plus a future of the raw response.
    ///
    /// When the caller abandons the request, because it drops the request
    /// during the send or the wait, or the deadline passes, the request sends
    /// its ID to `cancel`.
    pub(crate) async fn request_raw_pending(
        &self,
        request: Request,
        timeout_override: Option<Duration>,
        cancel: Option<CancelSender>,
    ) -> Result<(RequestId, Pending<JSONRPCResponse>)> {
        self.send_pending(request, timeout_override, cancel, Ok)
            .await
    }

    /// Send a request body and return its id plus a future that finishes its
    /// response with `finish`.
    ///
    /// The request starts its deadline before the send, so a blocked
    /// transport counts toward the deadline.
    async fn send_pending<Res, F>(
        &self,
        request: Request,
        timeout_override: Option<Duration>,
        cancel: Option<CancelSender>,
        finish: F,
    ) -> Result<(RequestId, Pending<Res>)>
    where
        Res: Send + 'static,
        F: FnOnce(JSONRPCResponse) -> Result<Res> + Send + 'static,
    {
        self.send_pending_with(request, timeout_override, cancel, finish, |_| {})
            .await
    }

    /// Send a request body as [`Self::send_pending`] does, and call
    /// `before_send` with its ID before the send, so that the caller can route
    /// the messages that answer it.
    async fn send_pending_with<Res, F, B>(
        &self,
        request: Request,
        timeout_override: Option<Duration>,
        cancel: Option<CancelSender>,
        finish: F,
        before_send: B,
    ) -> Result<(RequestId, Pending<Res>)>
    where
        Res: Send + 'static,
        F: FnOnce(JSONRPCResponse) -> Result<Res> + Send + 'static,
        B: FnOnce(&RequestId),
    {
        let timeout_ms = timeout_override.map_or_else(
            || self.inner.timeout_ms.load(Ordering::Relaxed),
            timeout_millis,
        );
        let (mut outbound, response_rx) = OutboundRequest::start(self, timeout_ms, cancel);
        let id = outbound.id.clone();
        before_send(&id);
        outbound.send(request).await?;
        let inner = Box::pin(async move { finish(outbound.response(response_rx).await?) });
        Ok((id, Pending { inner }))
    }

    /// Send a message through the transport.
    pub async fn send_message(&self, message: JSONRPCMessage) -> Result<()> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err(Error::ConnectionClosed);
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
            tx.send(message).await?;
            Ok(())
        } else {
            Err(Error::Transport("Not connected".to_string()))
        }
    }

    /// Send a notification.
    pub async fn send_notification(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<()> {
        let notification_params = params.map(|v| NotificationParams {
            _meta: None,
            other: match v {
                serde_json::Value::Object(map) => map,
                _ => serde_json::Map::new(),
            },
        });

        let notification = JSONRPCNotification {
            jsonrpc: JSONRPC_VERSION.to_string(),
            notification: Notification {
                method: method.to_string(),
                params: notification_params,
            },
        };

        self.send_message(JSONRPCMessage::Notification(notification))
            .await
    }

    /// Generate the next request ID.
    fn next_request_id(&self) -> RequestId {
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

    /// Extract the request ID key from a JSON-RPC response.
    fn response_id(response: &JSONRPCResponse) -> Option<RequestId> {
        match response {
            JSONRPCResponse::Result(result) => Some(result.id.clone()),
            JSONRPCResponse::Error(error) => error.id.clone(),
        }
    }

    /// Route an outcome to the pending request receiver, if present.
    fn settle(&self, id: &RequestId, outcome: Result<JSONRPCResponse>) {
        if let Some((_, pending)) = self.inner.pending_requests.remove(id) {
            if pending.response_tx.send(outcome).is_err() {
                tracing::debug!("Response receiver dropped for request {}", id);
            }
        } else {
            tracing::warn!("Received response for unknown request ID: {}", id);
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
        _ => Error::Protocol(format!("JSON-RPC error {}: {}", error.code, error.message)),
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
        schema::{ErrorObject, JSONRPCErrorResponse, JSONRPCResult, JSONRPCResultResponse},
        transport::{StreamTransport, Transport},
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
        let (_, pending) = handler
            .request_raw_pending(large_request(), Some(Duration::MAX), None)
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

        let result = timeout(
            Duration::from_secs(60),
            handler.request_raw_pending(
                large_request(),
                Some(Duration::from_secs(1)),
                Some(cancel_tx),
            ),
        )
        .await
        .expect("the deadline ends the send");

        assert!(
            matches!(result, Err(Error::Timeout { ref request_id, timeout_ms: 1000 }) if request_id == "test-1"),
            "Expected timeout error, got {:?}",
            result.map(|(id, _)| id)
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

        let send = handler.request_raw_pending(
            large_request(),
            Some(Duration::from_secs(60)),
            Some(cancel_tx),
        );
        // The caller stops waiting while the send is blocked.
        assert!(timeout(Duration::from_secs(1), send).await.is_err());

        assert!(handler.inner.pending_requests.is_empty());
        assert_eq!(
            cancel_rx.try_recv().expect("a cancellation notice"),
            RequestId::String("test-1".into())
        );
    }

    #[tokio::test]
    async fn a_dropped_pending_request_releases_its_slot_and_cancels() {
        let (handler, _peer) = handler_over(64 * 1024);
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        let (id, pending) = handler
            .request_raw_pending(large_request(), None, Some(cancel_tx))
            .await
            .expect("the request is sent");
        assert_eq!(handler.inner.pending_requests.len(), 1);

        drop(pending);

        assert!(handler.inner.pending_requests.is_empty());
        assert_eq!(cancel_rx.try_recv().expect("a cancellation notice"), id);
    }

    #[tokio::test]
    async fn an_answered_request_sends_no_cancellation() {
        let (handler, _peer) = handler_over(64 * 1024);
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        let (id, pending) = handler
            .request_raw_pending(large_request(), None, Some(cancel_tx))
            .await
            .expect("the request is sent");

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
        let (id, pending) = handler
            .request_raw_pending(large_request(), None, Some(cancel_tx))
            .await
            .expect("the request is sent");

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

        assert!(matches!(error, Error::Protocol(_)), "got {error:?}");
    }

    #[tokio::test]
    async fn a_transport_failure_reaches_the_caller_unchanged() {
        let (handler, _peer) = handler_over(64 * 1024);
        let (id, pending) = handler
            .request_raw_pending(large_request(), None, None)
            .await
            .expect("the request is sent");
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
