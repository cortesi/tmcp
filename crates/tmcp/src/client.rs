#[cfg(unix)]
use std::path::Path;
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    mem,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use futures::{SinkExt, StreamExt, future::try_join_all};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    process::{Child, Command},
    sync::{Mutex, mpsc},
    task::JoinHandle,
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::{
    Error, Result,
    connection::ClientHandler,
    context::ClientCtx,
    custom::{CustomRequest, check_payload, is_server_request_method},
    jsonrpc::{
        create_jsonrpc_notification, jsonrpc_response, params_object, parse_typed_notification,
        parse_typed_request,
    },
    request_handler::{
        ModernMeta, Pending, RequestHandler, TransportSink, error_from_response, timeout_millis,
    },
    schema::{legacy::InitializeResult, *},
    server::subscriptions::accept,
    subscriptions::{Subscription, SubscriptionRegistry},
    transport::{
        GenericDuplex, StdioTransport, StreamTransport, TcpClientTransport, Transport,
        TransportStream,
    },
};

/// Maximum number of queued outbound client notifications before backpressure
/// applies.
const CLIENT_NOTIFICATION_BUFFER: usize = 64;

/// The most rounds of client input that one request runs before it fails.
const MAX_INPUT_ROUNDS: usize = 8;

/// The poll interval of a task that suggests none, in milliseconds.
const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;

/// The shortest poll interval that `await_task` honors, in milliseconds.
const MIN_POLL_INTERVAL_MS: u64 = 10;

/// How long `init` waits for the answer to its `server/discover` probe before
/// it treats the server as legacy.
const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Default no-op implementation of ClientHandler for unit type
#[async_trait]
impl ClientHandler for () {
    // All methods use default implementations
}

/// MCP Client implementation
pub struct Client<C = ()>
where
    C: ClientHandler + Send,
{
    /// Tracks requests and routes responses.
    request_handler: RequestHandler,
    /// Connection callbacks for server-initiated requests (wrapped in Arc for
    /// sharing).
    connection: Arc<C>,
    /// Context used for connection callbacks.
    context: Option<ClientCtx>,
    /// Client name reported during initialization.
    name: String,
    /// Client version reported during initialization.
    version: String,
    /// Capabilities advertised to the server.
    client_capabilities: ClientCapabilities,
    /// MCP protocol versions in client preference order.
    protocol_versions: SupportedProtocolVersions,
    /// Tracks whether on_connect has been invoked for this connection.
    on_connect_called: bool,
    /// Background task driving the inbound message loop for the active
    /// connection.
    message_handler: Option<MessageLoop>,
    /// What the client learned from the server, after `init`.
    established: Option<Established>,
    /// How long the `server/discover` probe of `init` waits for an answer.
    discovery_timeout: Duration,
    /// The subscriptions of the client.
    subscriptions: Arc<SubscriptionRegistry>,
}

/// The message loop of a connection. Dropping it aborts the loop and releases
/// the transport, even while a request or a subscription outlives the
/// `Client`; such a request then fails.
struct MessageLoop {
    /// The task that runs the loop.
    task: JoinHandle<()>,
    /// The holder of the sending half of the transport.
    requests: RequestHandler,
}

impl MessageLoop {
    /// Abort the task and wait until it has fully stopped.
    async fn stop(mut self) {
        self.task.abort();
        (&mut self.task).await.ok();
    }
}

impl Drop for MessageLoop {
    fn drop(&mut self) {
        self.task.abort();
        self.requests.shutdown();
    }
}

/// Handle to an MCP server spawned as a subprocess.
///
/// Returned by [`Client::connect_process`] or [`Client::connect_child`] after
/// successfully initializing an MCP server. Contains the process handle for
/// lifecycle management and the server's initialization response.
pub struct SpawnedServer {
    /// The spawned server process.
    ///
    /// Use this to manage the process lifecycle (wait, kill, check status).
    pub process: Child,
    /// The description of the server: its software, capabilities, and
    /// instructions.
    pub server: ServerDescription,
}

/// What a client learns from the server when it establishes the protocol of a
/// connection.
struct Established {
    /// The description of the server.
    server: ServerDescription,
    /// The protocol version of the connection.
    version: ProtocolVersion,
    /// The versions that the server supports, as far as the client knows.
    supported: Vec<ProtocolVersion>,
}

/// The outcome of a `server/discover` probe.
enum Probe {
    /// A modern server that supports the probed version.
    Modern(Box<DiscoverResult>),
    /// A modern server that refuses the probed version, with the versions
    /// that it supports.
    Refused(Vec<ProtocolVersion>),
    /// No modern answer: the server is legacy.
    Legacy(Error),
    /// A failure that no fallback repairs.
    Failed(Error),
}

/// Configures a command for an MCP connection over child standard streams.
fn configure_process_stdio(command: &mut Command) {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
}

/// In-flight client request with its assigned JSON-RPC request id.
pub struct ClientRequestHandle<T> {
    /// Request id assigned before sending the JSON-RPC request.
    request_id: RequestId,
    /// Pending typed response.
    pending: Pending<T>,
}

impl<T> ClientRequestHandle<T> {
    /// Borrow the JSON-RPC request id assigned to this request.
    pub fn request_id(&self) -> &RequestId {
        &self.request_id
    }

    /// Split this handle into its request id and pending response future.
    pub fn into_parts(self) -> (RequestId, Pending<T>) {
        (self.request_id, self.pending)
    }
}

impl Client<()> {
    /// Create a new MCP client with default configuration.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            request_handler: RequestHandler::new(None, "req".to_string()),
            connection: Arc::new(()),
            context: None,
            name: name.into(),
            version: version.into(),
            client_capabilities: ClientCapabilities::default(),
            protocol_versions: SupportedProtocolVersions::default(),
            on_connect_called: false,
            message_handler: None,
            established: None,
            discovery_timeout: DEFAULT_DISCOVERY_TIMEOUT,
            subscriptions: Arc::default(),
        }
    }

    /// Set a custom handler for server-initiated requests.
    ///
    /// This method uses a **type state pattern**: it transforms `Client<()>`
    /// into `Client<C>` where `C` implements [`ClientHandler`]. This
    /// compile-time change ensures the handler is set before connecting,
    /// rather than allowing runtime failures from missing handlers.
    ///
    /// The handler receives callbacks when the server initiates requests:
    /// - [`ClientHandler::create_message`] - LLM sampling requests (if
    ///   capability enabled)
    /// - [`ClientHandler::list_roots`] - Filesystem root discovery
    /// - [`ClientHandler::elicit`] - User input requests
    /// - [`ClientHandler::custom_request`] - Requests with methods outside the
    ///   MCP schema
    ///
    /// Without a custom handler, the default `()` handler returns errors for
    /// server-initiated requests, which is appropriate for clients that don't
    /// need to respond to server callbacks.
    pub fn with_handler<C: ClientHandler>(self, handler: C) -> Client<C> {
        Client {
            request_handler: self.request_handler,
            connection: Arc::new(handler),
            context: self.context,
            name: self.name,
            version: self.version,
            client_capabilities: self.client_capabilities,
            protocol_versions: self.protocol_versions,
            on_connect_called: self.on_connect_called,
            message_handler: self.message_handler,
            established: self.established,
            discovery_timeout: self.discovery_timeout,
            subscriptions: self.subscriptions,
        }
    }

    /// Set the client capabilities.
    pub fn with_capabilities(mut self, capabilities: ClientCapabilities) -> Self {
        self.client_capabilities = capabilities;
        self
    }
}

impl<C> Client<C>
where
    C: ClientHandler + Send + 'static,
{
    /// Set the default request timeout for this connection. A change after
    /// the connect applies to later requests.
    ///
    /// The deadline of a request starts before its send, so a blocked
    /// transport counts toward it. A zero duration disables the deadline. See
    /// [`Self::without_request_timeout`].
    pub fn with_request_timeout(self, timeout: Duration) -> Self {
        self.request_handler.set_timeout(timeout_millis(timeout));
        self
    }

    /// Wait for every response without a deadline.
    ///
    /// Use this for a peer whose tools can block on a human decision, or for a
    /// handshake with a server that builds before it answers. Transport
    /// shutdown and cancellation still complete a pending request.
    pub fn without_request_timeout(self) -> Self {
        self.request_handler.set_timeout(0);
        self
    }

    /// Set how long [`Self::init`] waits for the answer to its
    /// `server/discover` probe before it treats the server as legacy.
    pub fn with_discovery_timeout(mut self, timeout: Duration) -> Self {
        self.discovery_timeout = timeout;
        self
    }

    /// Return the description of the server, after [`Self::init`].
    pub fn server(&self) -> Option<&ServerDescription> {
        self.established
            .as_ref()
            .map(|established| &established.server)
    }

    /// Return the protocol version of the connection, after [`Self::init`].
    pub fn protocol_version(&self) -> Option<&ProtocolVersion> {
        self.established
            .as_ref()
            .map(|established| &established.version)
    }

    /// Return the protocol versions that the server supports, after
    /// [`Self::init`]. A legacy server names only the version of the
    /// connection. Before `init` there are none.
    pub fn supported_versions(&self) -> &[ProtocolVersion] {
        self.established
            .as_ref()
            .map_or(&[], |established| &established.supported)
    }

    /// Return the era of the connection, after [`Self::init`].
    pub fn era(&self) -> Option<Era> {
        self.protocol_version().map(ProtocolVersion::era)
    }

    /// Connect using the provided transport, without the initialization
    /// handshake. Call [`Self::init`] next.
    pub async fn connect(&mut self, mut transport: Box<dyn Transport>) -> Result<()> {
        self.context = None;
        self.on_connect_called = false;
        self.established = None;
        self.request_handler.set_modern(None);
        transport.connect().await?;
        let stream = transport.framed()?;

        // Start the message handler task before storing transport
        self.start_message_handler(stream).await?;

        info!("MCP client connected");
        Ok(())
    }

    /// Disconnect the active transport and wait for its message loop to stop.
    ///
    /// Pending requests terminate with [`Error::ConnectionClosed`]. It is
    /// safe to call this method repeatedly, and the client can connect again
    /// after it returns.
    pub async fn disconnect(&mut self) {
        self.request_handler.shutdown();
        if let Some(handler) = self.message_handler.take() {
            handler.stop().await;
        }
        self.context = None;
        self.on_connect_called = false;
        self.established = None;
        self.request_handler.set_modern(None);
    }

    /// Returns whether this client has an active transport.
    ///
    /// This method does not send a request. It becomes false when the peer
    /// closes the transport or after [`Self::disconnect`] starts.
    pub fn is_connected(&self) -> bool {
        self.request_handler.is_connected()
    }

    /// Establish the protocol era of the connection, and describe the server.
    ///
    /// When the client offers a modern version, it probes the server with
    /// `server/discover`. A discover result with a shared modern version makes
    /// the connection modern: each later request carries the version, the
    /// capabilities, and the client info in its `_meta`. When the server
    /// refuses the version, the client probes once more with a modern version
    /// that the server names, or uses the legacy `initialize` handshake when
    /// the two share only a legacy version.
    ///
    /// An answer that no modern server gives, or none within the discovery
    /// timeout (see [`Self::with_discovery_timeout`]), also leads to
    /// `initialize` when the client offers a legacy version.
    ///
    /// Calling `init` triggers the `ClientHandler::on_connect` callback once
    /// the era is established.
    pub async fn init(&mut self) -> Result<ServerDescription>
    where
        C: Sync,
    {
        let result = self.establish().await;
        if result.is_err() {
            self.disconnect().await;
        }
        result
    }

    /// Probe for a modern server, and fall back to the legacy handshake.
    async fn establish(&mut self) -> Result<ServerDescription>
    where
        C: Sync,
    {
        if let Some(modern) = self.protocol_versions.of_era(Era::Modern) {
            let mut version = modern.preferred().clone();
            let mut retried = false;
            loop {
                match self.discover_as(&version).await {
                    Probe::Modern(mut result) => {
                        let supported = mem::take(&mut result.supported_versions);
                        let server = ServerDescription::from(*result);
                        self.established = Some(Established {
                            server: server.clone(),
                            version,
                            supported,
                        });
                        self.call_on_connect().await?;
                        return Ok(server);
                    }
                    Probe::Refused(supported) => {
                        match self.shared_version(Era::Modern, &supported) {
                            Some(shared) if !retried => {
                                version = shared;
                                retried = true;
                            }
                            Some(shared) => {
                                return Err(Error::Protocol(format!(
                                    "the server refuses the protocol version {shared}, which \
                                     it lists as supported"
                                )));
                            }
                            None if self.shared_version(Era::Legacy, &supported).is_some() => {
                                break;
                            }
                            None => return Err(self.no_shared_version(&supported)),
                        }
                    }
                    Probe::Legacy(_) if self.protocol_versions.supports_era(Era::Legacy) => break,
                    Probe::Legacy(error) => {
                        return Err(Error::Protocol(format!(
                            "the server does not speak a modern MCP version, and this client \
                             offers no legacy version: {error}"
                        )));
                    }
                    Probe::Failed(error) => return Err(error),
                }
            }
        }
        let client_info = Implementation::new(self.name.clone(), self.version.clone());
        let result = self
            .initialize(self.client_capabilities.clone(), client_info)
            .await?;
        Ok(result.into())
    }

    /// Send a `server/discover` probe as a modern client of `version`.
    async fn discover_as(&self, version: &ProtocolVersion) -> Probe {
        self.request_handler.set_modern(Some(ModernMeta {
            protocol_version: version.clone(),
            client_capabilities: self.client_capabilities.clone(),
            client_info: Some(Implementation::new(self.name.clone(), self.version.clone())),
            log_level: None,
        }));
        // A client with a legacy fallback waits for the probe at most the
        // discovery timeout; one without sends it as any other request.
        let fallback = self.protocol_versions.supports_era(Era::Legacy);
        let result: Result<DiscoverResult> = if fallback {
            let deadline = self
                .request_handler
                .timeout()
                .map_or(self.discovery_timeout, |timeout| {
                    timeout.min(self.discovery_timeout)
                });
            self.request_handler
                .request_with_timeout(ClientRequest::discover(), deadline)
                .await
        } else {
            self.request_handler
                .request(ClientRequest::discover())
                .await
        };
        let probe = match result {
            Ok(result) if result.supported_versions.contains(version) => {
                Probe::Modern(Box::new(result))
            }
            Ok(result) => Probe::Refused(result.supported_versions),
            Err(Error::UnsupportedProtocolVersion { supported, .. }) => Probe::Refused(
                supported
                    .iter()
                    .map(|version| ProtocolVersion::from(version.as_str()))
                    .collect(),
            ),
            Err(error @ (Error::HeaderMismatch(_) | Error::MissingClientCapability(_))) => {
                Probe::Failed(error)
            }
            // The caller must authorize before any request, of either era.
            Err(error @ (Error::ConnectionClosed | Error::AuthorizationFailed { .. })) => {
                Probe::Failed(error)
            }
            // Without a fallback, a slow server is not a legacy one.
            Err(error @ Error::Timeout { .. }) if !fallback => Probe::Failed(error),
            Err(error) => Probe::Legacy(error),
        };
        if !matches!(probe, Probe::Modern(_)) {
            self.request_handler.set_modern(None);
        }
        probe
    }

    /// Return the first version of `era` of this client that `supported`
    /// names.
    fn shared_version(&self, era: Era, supported: &[ProtocolVersion]) -> Option<ProtocolVersion> {
        self.protocol_versions
            .of_era(era)?
            .as_slice()
            .iter()
            .find(|version| supported.contains(version))
            .cloned()
    }

    /// Return the error for a server whose versions, `supported`, this client
    /// does not have.
    fn no_shared_version(&self, supported: &[ProtocolVersion]) -> Error {
        let list = |versions: &[ProtocolVersion]| {
            let versions: Vec<_> = versions.iter().map(ProtocolVersion::as_str).collect();
            versions.join(", ")
        };
        Error::Protocol(format!(
            "no shared protocol version: the server supports [{}], and this client offers [{}]",
            list(supported),
            list(self.protocol_versions.as_slice())
        ))
    }

    /// Connect to a TCP server and initialize the connection
    ///
    /// This is a convenience method that creates a TCP transport,
    /// connects to the server, and performs the initialization handshake.
    ///
    /// # Arguments
    /// * `addr` - Server address in the format "host:port" (e.g.,
    ///   "localhost:3000", "127.0.0.1:8080")
    pub async fn connect_tcp(&mut self, addr: impl Into<String>) -> Result<ServerDescription> {
        let transport = Box::new(TcpClientTransport::new(addr));
        self.connect(transport).await?;
        self.init().await
    }

    /// Connect to a Unix domain socket server at `path` and initialize the
    /// connection.
    #[cfg(unix)]
    pub async fn connect_unix(&mut self, path: impl AsRef<Path>) -> Result<ServerDescription> {
        let stream = UnixStream::connect(path).await?;
        self.connect(Box::new(StreamTransport::new(stream))).await?;
        self.init().await
    }

    /// Connect via stdio and initialize the connection
    ///
    /// This is a convenience method that creates a stdio transport,
    /// connects to the server, and performs the initialization handshake.
    pub async fn connect_stdio(&mut self) -> Result<ServerDescription> {
        let transport = Box::new(StdioTransport);
        self.connect(transport).await?;
        self.init().await
    }

    /// Connect using generic AsyncRead and AsyncWrite streams and initialize
    /// the connection.
    ///
    /// This method allows you to connect to a server using any pair of
    /// AsyncRead and AsyncWrite streams, such as process stdio, pipes,
    /// or custom implementations.
    ///
    /// Use [`connect_stream_raw`](Self::connect_stream_raw) if you need to
    /// control initialization manually.
    pub async fn connect_stream<R, W>(&mut self, reader: R, writer: W) -> Result<ServerDescription>
    where
        R: AsyncRead + Send + Sync + Unpin + 'static,
        W: AsyncWrite + Send + Sync + Unpin + 'static,
    {
        self.connect_stream_raw(reader, writer).await?;
        self.init().await
    }

    /// Connect using generic AsyncRead and AsyncWrite streams without
    /// initialization.
    ///
    /// This method establishes a transport connection but does not perform the
    /// MCP initialization handshake.
    pub async fn connect_stream_raw<R, W>(&mut self, reader: R, writer: W) -> Result<()>
    where
        R: AsyncRead + Send + Sync + Unpin + 'static,
        W: AsyncWrite + Send + Sync + Unpin + 'static,
    {
        let duplex = GenericDuplex::new(reader, writer);
        let transport = Box::new(StreamTransport::new(duplex));
        self.connect(transport).await
    }

    /// Spawn a process, connect to it, and initialize the MCP handshake.
    ///
    /// This method spawns a new process, establishes an MCP connection
    /// through its standard input and output streams, and runs the initialize
    /// handshake.
    ///
    /// # Arguments
    /// * `command` - A configured tokio::process::Command ready to be spawned
    ///
    /// # Returns
    /// Returns a [`SpawnedServer`] containing the process handle and server
    /// info.
    pub async fn connect_process(&mut self, mut command: Command) -> Result<SpawnedServer> {
        configure_process_stdio(&mut command);
        let process = command
            .spawn()
            .map_err(|error| Error::Transport(format!("Failed to spawn process: {error}")))?;
        self.connect_child(process).await
    }

    /// Connect to an already-spawned child and initialize the MCP handshake.
    ///
    /// The child must have piped standard input and output. This method takes
    /// ownership of those pipes, connects the client, and runs initialization.
    /// It kills the child if pipe attachment or initialization fails.
    pub async fn connect_child(&mut self, process: Child) -> Result<SpawnedServer> {
        let mut process = self.attach_child(process).await?;
        match self.init().await {
            Ok(server) => Ok(SpawnedServer { process, server }),
            Err(err) => {
                if let Err(kill_err) = process.kill().await {
                    warn!("Failed to kill process after init error: {}", kill_err);
                }
                Err(err)
            }
        }
    }

    /// Spawn a process and connect to it via its stdin/stdout without
    /// initialization.
    ///
    /// This method spawns a new process and establishes an MCP connection
    /// through its standard input and output streams.
    ///
    /// # Arguments
    /// * `command` - A configured tokio::process::Command ready to be spawned
    ///
    /// # Returns
    /// Returns the spawned Child process handle, allowing you to manage the
    /// process lifecycle (e.g., wait for completion, kill it, etc.)
    pub async fn connect_process_raw(&mut self, mut command: Command) -> Result<Child> {
        configure_process_stdio(&mut command);
        let child = command
            .spawn()
            .map_err(|error| Error::Transport(format!("Failed to spawn process: {error}")))?;
        self.attach_child(child).await
    }

    /// Attaches a child's piped standard streams without initialization.
    async fn attach_child(&mut self, mut child: Child) -> Result<Child> {
        let result =
            async {
                let stdin = child.stdin.take().ok_or_else(|| {
                    Error::Transport("Failed to capture process stdin".to_string())
                })?;
                let stdout = child.stdout.take().ok_or_else(|| {
                    Error::Transport("Failed to capture process stdout".to_string())
                })?;

                self.connect_stream_raw(stdout, stdin).await
            }
            .await;

        match result {
            Ok(()) => Ok(child),
            Err(error) => {
                if let Err(kill_error) = child.kill().await {
                    warn!("Failed to kill process after connection error: {kill_error}");
                }
                Err(error)
            }
        }
    }

    /// Send a request and return its id plus a typed response future.
    pub async fn request<T>(&self, request: ClientRequest) -> Result<(RequestId, Pending<T>)>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.request_handler.request_pending(request).await
    }

    /// Send a request and return a handle exposing its id and pending response.
    pub async fn request_handle<T>(&self, request: ClientRequest) -> Result<ClientRequestHandle<T>>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let (request_id, pending) = self.request(request).await?;
        Ok(ClientRequestHandle {
            request_id,
            pending,
        })
    }

    /// Send a request with a per-request timeout overriding the connection
    /// default, and return a handle exposing its id and pending response.
    ///
    /// The deadline starts before the send, not when the caller first polls
    /// the pending response. A zero duration disables the deadline of this
    /// request.
    pub async fn request_handle_with_timeout<T>(
        &self,
        request: ClientRequest,
        timeout: Duration,
    ) -> Result<ClientRequestHandle<T>>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let (request_id, pending) = self
            .request_handler
            .request_pending_with_timeout(request, Some(timeout))
            .await?;
        Ok(ClientRequestHandle {
            request_id,
            pending,
        })
    }

    /// Send a request with a per-request timeout overriding the connection
    /// default, and wait for the typed response.
    pub async fn request_with_timeout<T>(
        &self,
        request: ClientRequest,
        timeout: Duration,
    ) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.request_handler
            .request_with_timeout(request, timeout)
            .await
    }

    /// Wait for an in-flight request, cancelling it if `cancel` resolves first.
    ///
    /// Local cancellation sends `notifications/cancelled`, drops the pending
    /// response future, and returns [`Error::Cancelled`]. The remote server may
    /// still continue work after receiving the advisory cancellation notice.
    pub async fn wait_cancellable<T, F>(
        &self,
        handle: ClientRequestHandle<T>,
        cancel: F,
    ) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
        F: Future<Output = ()> + Send,
    {
        let request_id = handle.request_id.clone();
        let mut pending = handle.pending;
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            () = &mut cancel => {
                drop(pending);
                Err(Error::Cancelled {
                    request_id: request_id.to_string(),
                })
            }
            result = &mut pending => result,
        }
    }

    /// Notify the server that an in-flight request is cancelled.
    pub async fn cancel(&self, request_id: RequestId) -> Result<()> {
        let params = serde_json::json!({ "requestId": request_id });
        self.send_notification("notifications/cancelled", Some(params))
            .await
    }

    /// Send a custom request to the server and wait for its result.
    ///
    /// The server answers with
    /// [`ServerHandler::custom_request`](crate::ServerHandler::custom_request),
    /// in both eras, and the result decodes into `T`. A modern connection adds
    /// the protocol fields to the `_meta` of the request. The deadline of the
    /// request starts before its send. Dropping the future cancels the
    /// request: the client sends `notifications/cancelled`, also when the
    /// deadline passes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PayloadTooLarge`] when the params or the result are
    /// larger than the payload limit of the request, and
    /// [`Error::MethodNotFound`] when the server has no answer for the method.
    pub async fn send_request<T>(&self, request: CustomRequest) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let (body, timeout_override, payload_limit) = request.prepare()?;
        let method = body.method.clone();
        let (_, pending) = self
            .request_handler
            .request_custom_pending(body, timeout_override)
            .await?;
        let response = pending.await?;
        if let JSONRPCResponse::Result(result) = &response {
            check_payload(&method, &result.result, payload_limit)?;
        }
        RequestHandler::decode_response(&method, false, response)
    }

    /// Send a request and wait for response.
    async fn request_and_wait<T>(&self, request: ClientRequest) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        self.request_handler.request(request).await
    }

    /// Send a request that may ask for client input, and drive its rounds.
    ///
    /// An input-required result goes to the client handler: each input
    /// request to [`ClientHandler::elicit`], [`ClientHandler::create_message`],
    /// or [`ClientHandler::list_roots`], at the same time. The request then
    /// goes again, with a new ID, the answers, and the exact request state.
    /// A server that asks more than a bound of times fails the request.
    async fn request_with_input<T>(&self, mut request: ClientRequest) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        for _ in 0..MAX_INPUT_ROUNDS {
            match self.request_and_wait::<T>(request.clone()).await {
                Err(Error::InputRequired(input)) => {
                    let responses = match input.input_requests.is_empty() {
                        true => None,
                        false => Some(self.answer_requests(&input.input_requests).await?),
                    };
                    request.set_input(responses, input.request_state);
                }
                outcome => return outcome,
            }
        }
        Err(Error::Protocol(format!(
            "the server asked for client input more than {MAX_INPUT_ROUNDS} times"
        )))
    }

    /// Answer input requests with the client handler, all at the same time.
    async fn answer_requests(&self, requests: &InputRequests) -> Result<InputResponses> {
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| Error::InternalError("Client context not available".into()))?;
        let answers = requests.iter().map(|(key, ask)| async move {
            let answer = match ask {
                InputRequest::Elicit(params) => {
                    serde_json::to_value(self.connection.elicit(context, (**params).clone()).await?)
                }
                InputRequest::CreateMessage(params) => serde_json::to_value(
                    self.connection
                        .create_message(context, (**params).clone())
                        .await?,
                ),
                InputRequest::ListRoots(_) => {
                    serde_json::to_value(self.connection.list_roots(context).await?)
                }
            }?;
            Ok::<_, Error>((key.clone(), answer))
        });
        let answers = try_join_all(answers).await?;
        Ok(InputResponses(answers.into_iter().collect()))
    }

    /// Send a notification to the server
    async fn send_notification(&self, method: &str, params: Option<Value>) -> Result<()> {
        self.request_handler.send_notification(method, params).await
    }

    /// Invoke the connection callback if it has not run yet.
    async fn call_on_connect(&mut self) -> Result<()> {
        if self.on_connect_called {
            return Ok(());
        }

        let context = self.context.as_ref().ok_or_else(|| {
            Error::InternalError("Client context not available for on_connect".into())
        })?;
        self.connection.on_connect(context).await?;
        self.on_connect_called = true;
        Ok(())
    }

    /// Start the background task that handles incoming messages
    async fn start_message_handler(&mut self, stream: Box<dyn TransportStream>) -> Result<()> {
        // Stop any prior handler (e.g., on reconnect) and wait for it to wind
        // down completely before touching shared state, so a stale task's
        // shutdown cannot clear the newly installed transport.
        if let Some(prior) = self.message_handler.take() {
            prior.stop().await;
        }

        let request_handler = self.request_handler.clone();

        // Split the transport stream into read and write halves
        let (tx, mut rx) = stream.split();

        // Wrap the sink in an Arc<Mutex> for sharing
        let tx = Arc::new(Mutex::new(tx));

        // Store the sender half for sending messages
        self.request_handler.set_transport(tx.clone());

        // Clone the connection for use in the handler
        let connection = self.connection.clone();

        // Create mpsc channel for client notifications
        let (client_notification_tx, mut client_notification_rx) =
            mpsc::channel(CLIENT_NOTIFICATION_BUFFER);

        // Keep abandoned-request cancellations off the bounded notification
        // queue, so a full application queue cannot strand remote work.
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        self.request_handler.set_cancellations(Some(cancel_tx));

        // Create the context for the connection
        let context = ClientCtx::new(client_notification_tx);
        self.context = Some(context.clone());

        // Clone sink for notification handler
        let notification_sink = tx.clone();
        let subscriptions = Arc::clone(&self.subscriptions);

        // Spawn a task to handle incoming messages
        let handle = tokio::spawn(async move {
            debug!("Message handler started");
            // Aborting the loop must wake the handlers of this connection too.
            let closed = CancellationToken::new();
            let cancel_requests = closed.clone().drop_guard();

            loop {
                tokio::select! {
                    // Handle incoming messages from server
                    result = rx.next() => {
                        match result {
                            Some(Ok(mut incoming)) => {
                                let failure = incoming.extensions.remove::<Error>();
                                let message = incoming.message;
                                debug!("Received {}", message.summary());

                                match message {
                                    JSONRPCMessage::Response(response) => match failure {
                                        Some(error) => {
                                            request_handler.handle_failure(&response, error);
                                        }
                                        None => request_handler.handle_response(response).await,
                                    },
                                    JSONRPCMessage::Notification(notification) => {
                                        // Convert the JSON-RPC notification into a typed
                                        // ServerNotification and pass it to the connection handler.
                                        if let Err(err) = handle_server_notification(connection.as_ref(), &context, &subscriptions, notification).await {
                                            error!("Failed to handle server notification: {}", err);
                                        }
                                    }
                                    JSONRPCMessage::Request(request) if request_handler.modern().is_some() => {
                                        // The modern era has no requests from server to
                                        // client.
                                        warn!("Refusing request {} from a modern server", request.request.method);
                                        let response = jsonrpc_response::<()>(
                                            request.id,
                                            Err(Error::MethodNotFound(request.request.method)),
                                        );
                                        let mut sink = tx.lock().await;
                                        if let Err(e) = sink.send(JSONRPCMessage::Response(response)).await {
                                            error!("Failed to send response to server: {}", e);
                                        }
                                    }
                                    JSONRPCMessage::Request(request) => {
                                        // Register the request before the next read so a
                                        // cancellation can reach it before the task starts.
                                        let ctx = context.begin_request(&request.id, &closed);
                                        spawn_server_request(connection.clone(), ctx, request, &tx);
                                    }
                                }
                            }
                            // Answer a malformed request of the server that has
                            // an ID, and keep the connection.
                            Some(Err(Error::MalformedMessage(malformed))) => {
                                warn!("Malformed JSON-RPC message: {malformed}");
                                if let Some(response) = malformed.response.filter(|response| response.id.is_some())
                                    && let Err(e) = tx.lock().await.send(JSONRPCMessage::Response(JSONRPCResponse::Error(*response))).await
                                {
                                    error!("Failed to answer a malformed request: {}", e);
                                }
                            }
                            Some(Err(e)) => {
                                error!("Error receiving message: {}", e);
                                request_handler.shutdown();
                                break;
                            }
                            None => {
                                info!("Server disconnected");
                                request_handler.shutdown();
                                break;
                            }
                        }
                    }

                    // Forward client notifications to server
                    Some(notification) = client_notification_rx.recv() => {
                        let jsonrpc_notification = create_jsonrpc_notification(&notification);
                        let mut sink = notification_sink.lock().await;
                        if let Err(e) = sink.send(JSONRPCMessage::Notification(jsonrpc_notification)).await {
                            error!("Error sending notification to server: {}", e);
                            request_handler.shutdown();
                            break;
                        }
                    }

                    // Tell the server about each request that this client
                    // stopped waiting for, including one whose deadline passed.
                    Some(request_id) = cancel_rx.recv() => {
                        let notification = ClientNotification::cancelled(
                            Some(request_id),
                            Some("the client stopped waiting for the response".to_owned()),
                        );
                        let message = create_jsonrpc_notification(&notification);
                        let mut sink = notification_sink.lock().await;
                        if let Err(e) = sink.send(JSONRPCMessage::Notification(message)).await {
                            error!("Error sending cancellation to server: {}", e);
                            request_handler.shutdown();
                            break;
                        }
                    }
                }
            }

            request_handler.shutdown();
            drop(cancel_requests);

            // Clean up connection
            if let Err(e) = connection.on_shutdown(&context).await {
                error!("Error during client shutdown: {}", e);
            }

            info!("Message handler stopped");
        });
        self.message_handler = Some(MessageLoop {
            task: handle,
            requests: self.request_handler.clone(),
        });

        Ok(())
    }
}

/// MCP protocol methods for server interaction.
///
/// These methods implement the client-side MCP protocol operations
/// for communicating with an MCP server.
impl<C> Client<C>
where
    C: ClientHandler + Send + Sync + 'static,
{
    /// Replace the MCP protocol versions offered by this client.
    pub fn with_protocol_versions(mut self, versions: SupportedProtocolVersions) -> Self {
        self.protocol_versions = versions;
        self
    }

    /// Run the legacy `initialize` handshake with the configured versions and
    /// capabilities. Prefer [`Self::init`], which also detects modern servers.
    ///
    /// The client offers its preferred legacy version. The handshake exists
    /// only in the legacy era.
    pub async fn initialize(
        &mut self,
        capabilities: ClientCapabilities,
        client_info: Implementation,
    ) -> Result<InitializeResult> {
        let result = async {
            let offered = self
                .protocol_versions
                .of_era(Era::Legacy)
                .ok_or_else(|| Error::RequiresLegacy("the initialize handshake".to_owned()))?;
            self.request_handler.set_modern(None);
            let request =
                ClientRequest::initialize(offered.preferred().clone(), capabilities, client_info);
            let result: InitializeResult = self.request_and_wait(request).await?;
            if !offered.contains(&result.protocol_version) {
                return Err(Error::Protocol(format!(
                    "server selected unsupported protocol version `{}`",
                    result.protocol_version
                )));
            }

            // Send the initialized notification to complete the handshake.
            self.send_notification("notifications/initialized", None)
                .await?;
            self.established = Some(Established {
                server: result.clone().into(),
                version: result.protocol_version.clone(),
                supported: vec![result.protocol_version.clone()],
            });
            self.call_on_connect().await?;
            Ok(result)
        }
        .await;
        if result.is_err() {
            self.disconnect().await;
        }
        result
    }

    /// Check that the server answers.
    ///
    /// A legacy connection sends `ping`. The modern era has no ping, so a
    /// modern connection sends `server/discover`, which every modern server
    /// answers.
    pub async fn ping(&self) -> Result<()> {
        if self.request_handler.modern().is_some() {
            let _: DiscoverResult = self.request_and_wait(ClientRequest::discover()).await?;
        } else {
            let _: EmptyResult = self.request_and_wait(ClientRequest::ping()).await?;
        }
        Ok(())
    }

    /// List available tools with optional pagination
    pub async fn list_tools(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListToolsResult> {
        self.request_and_wait(ClientRequest::list_tools(cursor.into()))
            .await
    }

    /// Call a tool with the given name and arguments.
    ///
    /// Arguments can be any serializable type. For tools that take no
    /// arguments, pass `()` which serializes to an empty JSON object `{}`.
    /// This is the idiomatic way to call parameter-less tools.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // With a struct
    /// #[derive(Serialize)]
    /// struct EchoArgs { message: String }
    /// let result = client.call_tool("echo", EchoArgs { message: "hello".into() }).await?;
    ///
    /// // With no arguments - () serializes to {}
    /// let result = client.call_tool("ping", ()).await?;
    ///
    /// // HashMap also works for dynamic arguments
    /// let mut args = HashMap::new();
    /// args.insert("key", "value");
    /// let result = client.call_tool("dynamic", args).await?;
    /// ```
    pub async fn call_tool(
        &self,
        name: impl Into<String> + Send,
        arguments: impl Serialize + Send,
    ) -> Result<CallToolResult> {
        let response = self.call_tool_response(name, arguments).await?;
        self.finish_call(response).await
    }

    /// Call a tool with a request-scoped progress token.
    ///
    /// Servers may mirror progress with `notifications/progress` while this
    /// request is in flight. Hosts are not required to display those
    /// notifications, so callers should still use durable tool APIs when they
    /// need recoverable progress.
    pub async fn call_tool_with_progress(
        &self,
        name: impl Into<String> + Send,
        arguments: impl Serialize + Send,
        progress_token: ProgressToken,
    ) -> Result<CallToolResult> {
        let args = crate::Arguments::from_struct(arguments)?;
        let request = ClientRequest::CallTool {
            name: name.into(),
            arguments: Some(args),
            input_responses: None,
            request_state: None,
            _meta: Some(RequestMeta {
                progress_token: Some(progress_token),
                ..RequestMeta::default()
            }),
        };
        let response = self.request_with_input(request).await?;
        self.finish_call(response).await
    }

    /// Call a tool, and return its result or the handle of the task that
    /// the server created for it.
    ///
    /// A server answers with a task only when the client declares the Tasks
    /// extension ([`schema::TASKS_EXTENSION`]) on a modern connection.
    /// [`Client::await_task`] then waits for its result; [`Client::call_tool`]
    /// does both.
    pub async fn call_tool_response(
        &self,
        name: impl Into<String> + Send,
        arguments: impl Serialize + Send,
    ) -> Result<CallToolResponse> {
        let args = crate::Arguments::from_struct(arguments)?;
        let request = ClientRequest::call_tool(name, Some(args));
        self.request_with_input(request).await
    }

    /// Return the result of a tool call response, waiting for its task.
    async fn finish_call(&self, response: CallToolResponse) -> Result<CallToolResult> {
        match response {
            CallToolResponse::Result(result) => Ok(result),
            CallToolResponse::Task(task) => self.await_task(&task.task_id).await,
        }
    }

    /// Wait for the task `task_id` of a tool call to finish, and return its
    /// result. Tasks extension only.
    ///
    /// The client polls `tasks/get` at the task's `pollIntervalMs`, and
    /// answers each new input request through `tasks/update` with the client
    /// handler. A failed task is its JSON-RPC error, and a cancelled one is
    /// [`Error::Cancelled`].
    pub async fn await_task(&self, task_id: &str) -> Result<CallToolResult> {
        let mut answered = HashSet::new();
        loop {
            let task = self.get_task(task_id).await?;
            match task.state {
                TaskState::Completed { result } => {
                    return Ok(serde_json::from_value(Value::Object(result))?);
                }
                TaskState::Failed { error } => {
                    return Err(error_from_response("tools/call", error));
                }
                TaskState::Cancelled => {
                    return Err(Error::Cancelled {
                        request_id: task_id.to_owned(),
                    });
                }
                TaskState::InputRequired { mut input_requests } => {
                    // Each key names one request over the task's life, so a
                    // key seen before is already answered.
                    input_requests.0.retain(|key, _| !answered.contains(key));
                    if !input_requests.is_empty() {
                        answered.extend(input_requests.0.keys().cloned());
                        let responses = self.answer_requests(&input_requests).await?;
                        self.update_task(task_id, responses).await?;
                        continue;
                    }
                }
                TaskState::Working => {}
            }
            let interval = task.poll_interval_ms.unwrap_or(DEFAULT_POLL_INTERVAL_MS);
            sleep(Duration::from_millis(interval.max(MIN_POLL_INTERVAL_MS))).await;
        }
    }

    /// Call a tool and deserialize the JSON text response into a typed result.
    ///
    /// This is a convenience method for tools that return JSON in their text
    /// content. It:
    /// 1. Serializes the arguments
    /// 2. Calls the tool
    /// 3. Extracts the first text content block
    /// 4. Parses it as JSON and deserializes into type `R`
    ///
    /// # Example
    ///
    /// ```ignore
    /// #[derive(Serialize)]
    /// struct CalcArgs { a: i32, b: i32 }
    ///
    /// #[derive(Deserialize)]
    /// struct CalcResult { sum: i32 }
    ///
    /// let result: CalcResult = client.call_tool_json("add", CalcArgs { a: 1, b: 2 }).await?;
    /// ```
    pub async fn call_tool_json<R: DeserializeOwned>(
        &self,
        name: impl Into<String> + Send,
        arguments: impl Serialize + Send,
    ) -> Result<R> {
        let tool_name = name.into();
        let result = self.call_tool(tool_name.clone(), arguments).await?;

        if result.is_error.unwrap_or(false) {
            let message = if !result.content.is_empty() {
                result.all_text()
            } else if let Some(structured) = &result.structured_content {
                serde_json::to_string(structured).unwrap_or_default()
            } else {
                "Unknown error".to_string()
            };
            return Err(Error::tool_execution_failed(tool_name, message));
        }

        result
            .extract_as(ToolResultMode::FirstJsonText)
            .map_err(|error| match error {
                ToolResultDecodeError::Extract(ToolResultExtractError::MissingTextContent) => {
                    Error::Protocol("Tool returned no text content".into())
                }
                ToolResultDecodeError::Extract(ToolResultExtractError::InvalidJsonText {
                    message,
                })
                | ToolResultDecodeError::Deserialize { message } => Error::JsonParse {
                    message: format!("Failed to parse tool response: {message}"),
                },
                other => Error::JsonParse {
                    message: format!("Failed to parse tool response: {other}"),
                },
            })
    }

    /// Call a tool and deserialize the structured content into a typed result.
    ///
    /// This is a convenience method for tools that return structured content.
    pub async fn call_tool_structured<R: DeserializeOwned>(
        &self,
        name: impl Into<String> + Send,
        arguments: impl Serialize + Send,
    ) -> Result<R> {
        let tool_name = name.into();
        let result = self.call_tool(tool_name.clone(), arguments).await?;

        if result.is_error.unwrap_or(false) {
            let message = if !result.content.is_empty() {
                result.all_text()
            } else if let Some(structured) = &result.structured_content {
                serde_json::to_string(structured).unwrap_or_default()
            } else {
                "Unknown error".to_string()
            };
            return Err(Error::tool_execution_failed(tool_name, message));
        }

        result
            .extract_as(ToolResultMode::Structured)
            .map_err(|error| {
                let message = match error {
                    ToolResultDecodeError::Extract(
                        ToolResultExtractError::MissingStructuredContent,
                    ) => "no structured content in tool result".to_owned(),
                    ToolResultDecodeError::Deserialize { message } => message,
                    other => other.to_string(),
                };
                Error::JsonParse {
                    message: format!("Failed to parse tool structured content: {message}"),
                }
            })
    }

    /// List available resources with optional pagination
    pub async fn list_resources(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListResourcesResult> {
        self.request_and_wait(ClientRequest::list_resources(cursor.into()))
            .await
    }

    /// List resource templates with optional pagination
    pub async fn list_resource_templates(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListResourceTemplatesResult> {
        self.request_and_wait(ClientRequest::list_resource_templates(cursor.into()))
            .await
    }

    /// Read a resource by URI
    pub async fn read_resource(&self, uri: impl Into<String> + Send) -> Result<ReadResourceResult> {
        self.request_with_input(ClientRequest::read_resource(uri))
            .await
    }

    /// Subscribe to resource updates
    ///
    /// Legacy only: a modern connection subscribes with `subscriptions/listen`.
    pub async fn subscribe_resource(&self, uri: impl Into<String> + Send) -> Result<()> {
        self.require_legacy("resources/subscribe")?;
        let _: EmptyResult = self.request_and_wait(ClientRequest::subscribe(uri)).await?;
        Ok(())
    }

    /// Unsubscribe from resource updates
    ///
    /// Legacy only: a modern connection ends its `subscriptions/listen`
    /// stream instead.
    pub async fn unsubscribe_resource(&self, uri: impl Into<String> + Send) -> Result<()> {
        self.require_legacy("resources/unsubscribe")?;
        let _: EmptyResult = self
            .request_and_wait(ClientRequest::unsubscribe(uri))
            .await?;
        Ok(())
    }

    /// List available prompts with optional pagination
    pub async fn list_prompts(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListPromptsResult> {
        self.request_and_wait(ClientRequest::list_prompts(cursor.into()))
            .await
    }

    /// Get a prompt by name with optional arguments
    pub async fn get_prompt(
        &self,
        name: impl Into<String> + Send,
        arguments: Option<HashMap<String, String>>,
    ) -> Result<GetPromptResult> {
        self.request_with_input(ClientRequest::get_prompt(name, arguments))
            .await
    }

    /// Handle completion requests
    pub async fn complete(
        &self,
        reference: Reference,
        argument: ArgumentInfo,
        context: Option<CompleteContext>,
    ) -> Result<CompleteResult> {
        self.request_and_wait(ClientRequest::complete(reference, argument, context))
            .await
    }

    /// Set the logging level
    ///
    /// A legacy connection sends `logging/setLevel`. A modern connection
    /// sets the log level of each later request instead, in its `_meta`.
    pub async fn set_level(&self, level: LoggingLevel) -> Result<()> {
        if self.request_handler.set_modern_log_level(level) {
            return Ok(());
        }
        let _: EmptyResult = self
            .request_and_wait(ClientRequest::set_level(level))
            .await?;
        Ok(())
    }

    /// Subscribe to the change notifications that `filter` selects.
    ///
    /// A modern connection opens a `subscriptions/listen` request and waits
    /// for its acknowledgment, which names the types that the server agreed to
    /// send. A legacy connection has no subscriptions: the client follows the
    /// filter among the notifications of the connection, subscribes to its
    /// resources, and accepts the types that the server capabilities
    /// advertise. Change notifications also reach
    /// [`ClientHandler::notification`].
    ///
    /// # Errors
    ///
    /// Returns an error when the client has not run [`Self::init`], or the
    /// server refuses the subscription.
    pub async fn listen(&self, filter: SubscriptionFilter) -> Result<Subscription> {
        let server = self
            .server()
            .ok_or_else(|| Error::InvalidRequest("listen needs an initialized client".into()))?;
        if self.request_handler.modern().is_some() {
            return Subscription::open_modern(
                &self.request_handler,
                Arc::clone(&self.subscriptions),
                filter,
            )
            .await;
        }
        let accepted = accept(&filter, &server.capabilities);
        for uri in accepted.resource_subscriptions.iter().flatten() {
            self.subscribe_resource(uri.clone()).await?;
        }
        Ok(Subscription::open_legacy(
            self.subscriptions.next_legacy_id(),
            Arc::clone(&self.subscriptions),
            accepted,
            self.request_handler.clone(),
        ))
    }

    /// Fail with [`Error::RequiresLegacy`] on a modern connection.
    fn require_legacy(&self, operation: &str) -> Result<()> {
        if self.request_handler.modern().is_some() {
            Err(Error::RequiresLegacy(operation.to_owned()))
        } else {
            Ok(())
        }
    }

    /// Return the state of a task. Tasks extension only.
    pub async fn get_task(&self, task_id: impl Into<String> + Send) -> Result<Task> {
        self.request_and_wait(ClientRequest::get_task(task_id))
            .await
    }

    /// Answer the input requests of a task. Tasks extension only.
    pub async fn update_task(
        &self,
        task_id: impl Into<String> + Send,
        input_responses: InputResponses,
    ) -> Result<()> {
        self.request_and_wait::<EmptyResult>(ClientRequest::update_task(task_id, input_responses))
            .await
            .map(drop)
    }

    /// Ask the server to cancel a task. Cancellation is cooperative: the task
    /// may still finish. Tasks extension only.
    pub async fn cancel_task(&self, task_id: impl Into<String> + Send) -> Result<()> {
        self.request_and_wait::<EmptyResult>(ClientRequest::cancel_task(task_id))
            .await
            .map(drop)
    }
}

/// Run a server request without blocking the client's response dispatch.
/// A handler can outlive its connection while it finishes its work, so it
/// borrows the transport only to send its answer.
fn spawn_server_request<C: ClientHandler + 'static>(
    connection: Arc<C>,
    context: ClientCtx,
    request: JSONRPCRequest,
    sink: &TransportSink,
) {
    info!("Client received request from server: {:?}", request.id);
    let sink = Arc::downgrade(sink);
    tokio::spawn(async move {
        let response = handle_server_request(connection.as_ref(), &context, request).await;
        if context.finish_request() {
            info!(
                "Client suppressing response for cancelled request: {:?}",
                context.request_id()
            );
            return;
        }
        let Some(sink) = sink.upgrade() else {
            return;
        };
        // The peer can leave while the response waits for the writer or for
        // space in the transport. Release the writer in either case.
        let send = async {
            sink.lock()
                .await
                .send(JSONRPCMessage::Response(response))
                .await
        };
        let result = tokio::select! {
            biased;
            () = context.cancelled() => return,
            result = send => result,
        };
        if let Err(e) = result {
            error!("Failed to send response to server: {}", e);
        }
    });
}

/// Handle a request from the server using the ClientHandler trait.
///
/// `context` is the context of this request. A standard request goes to
/// [`ClientHandler::handle_request`], and each other method to
/// [`ClientHandler::custom_request`].
pub async fn handle_server_request<C: ClientHandler + ?Sized>(
    connection: &C,
    context: &ClientCtx,
    request: JSONRPCRequest,
) -> JSONRPCResponse {
    let JSONRPCRequest {
        id,
        request: Request { method, params },
        ..
    } = request;

    let result = if is_server_request_method(&method) {
        match parse_typed_request::<ServerRequest>(&method, params) {
            Ok(server_request) => connection.handle_request(context, server_request).await,
            Err(e) => Err(e),
        }
    } else {
        handle_custom_request(connection, context, &method, params).await
    };
    jsonrpc_response(id, result)
}

/// Check the params of a custom request against the limit of the handler, and
/// pass the request to it.
async fn handle_custom_request<C: ClientHandler + ?Sized>(
    connection: &C,
    context: &ClientCtx,
    method: &str,
    params: Option<RequestParams>,
) -> Result<Value> {
    let params = params.map(params_object).transpose()?;
    if let Some(params) = &params {
        check_payload(method, params, connection.custom_request_limit())?;
    }
    connection
        .custom_request(context, method, params.map(Value::Object))
        .await
}

/// Convert a JSON-RPC notification into a typed ServerNotification and pass it
/// to the connection implementation for further handling.
///
/// A cancellation notification also cancels the server request that it names.
async fn handle_server_notification<C: ClientHandler>(
    connection: &C,
    context: &ClientCtx,
    subscriptions: &SubscriptionRegistry,
    notification: JSONRPCNotification,
) -> Result<()> {
    let meta = notification
        .notification
        .params
        .as_ref()
        .and_then(|params| params._meta.clone());
    let typed = parse_typed_notification::<ServerNotification>(notification.notification)?;
    subscriptions.deliver(&typed, meta.as_ref());
    if let ServerNotification::Cancelled {
        request_id: Some(request_id),
        ..
    } = &typed
    {
        context.mark_cancelled(request_id);
    }
    connection.notification(context, typed).await
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        future::pending,
        sync::{Arc, Mutex as StdMutex},
        time::Instant,
    };

    use tokio::{
        io::duplex,
        process::Command,
        sync::{Mutex, oneshot},
        time::{Duration, sleep, timeout},
    };

    use super::*;

    #[test]
    fn test_pagination_api() {
        // This test just verifies the API is ergonomic - it doesn't run async
        // code
        let client = Client::new("test-client", "1.0.0");

        // These should all compile cleanly
        drop(async {
            // Simple calls without cursors - passing None
            client.list_tools(None).await.unwrap();
            client.list_resources(None).await.unwrap();
            client.list_prompts(None).await.unwrap();
            client.list_resource_templates(None).await.unwrap();

            // Calls with cursor as Cursor type
            let cursor = Cursor::from("cursor");
            client.list_tools(cursor.clone()).await.unwrap();
            client.list_resources(cursor.clone()).await.unwrap();
            client.list_prompts(cursor.clone()).await.unwrap();
            client.list_resource_templates(cursor).await.unwrap();

            // Calls with explicit Some(Cursor)
            client
                .list_tools(Some(Cursor::from("some_cursor")))
                .await
                .unwrap();
            client
                .list_resources(Some(Cursor::from("some_cursor")))
                .await
                .unwrap();
            client
                .list_prompts(Some(Cursor::from("some_cursor")))
                .await
                .unwrap();
            client
                .list_resource_templates(Some(Cursor::from("some_cursor")))
                .await
                .unwrap();
        });
    }

    #[test]
    fn test_call_tool_api() {
        // Define struct for testing Serialize arguments
        #[derive(serde::Serialize)]
        struct MyParams {
            key: String,
        }

        // This test just verifies the API is ergonomic - it doesn't run async
        // code
        let client = Client::new("test-client", "1.0.0");

        // These should all compile cleanly
        drop(async {
            // Call without arguments - pass () which serializes to empty object
            client.call_tool("my_tool", ()).await.unwrap();

            // Call with String for tool name
            let tool_name = "another_tool".to_string();
            client.call_tool(tool_name, ()).await.unwrap();

            // Call with &String
            let tool_name = "third_tool".to_string();
            client.call_tool(&tool_name, ()).await.unwrap();

            // Call with HashMap arguments directly (implements Serialize)
            let mut args = HashMap::new();
            args.insert("param".to_string(), serde_json::json!("value"));
            client.call_tool("tool_with_args", args).await.unwrap();

            // Call with a struct that implements Serialize
            let params = MyParams {
                key: "value".to_string(),
            };
            client.call_tool("tool_with_struct", params).await.unwrap();
        });
    }

    use crate::{
        connection::{ClientHandler as ClientHandlerTrait, ServerHandler as ServerHandlerTrait},
        context::{ClientCtx as ClientCtxType, ServerCtx},
        schema::{ClientNotification, ServerNotification},
        server::{Server, ServerHandle},
        transport::{GenericDuplex, StreamTransport, TestTransport},
    };

    async fn setup_client_server() -> (Client, ServerHandle) {
        // Create a minimal test connection
        #[derive(Debug, Default)]
        struct TestConnection;

        #[async_trait::async_trait]
        impl ServerHandlerTrait for TestConnection {
            async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
                Ok(ServerDescription::new("test-server").with_version("1.0.0"))
            }
        }

        let (client_transport, server_transport) = TestTransport::create_pair();

        let server = Server::new(TestConnection::default);
        let server_handle = ServerHandle::from_transport(server, server_transport)
            .await
            .expect("Failed to start server");

        let mut client = Client::new("test-client", "1.0.0")
            .with_protocol_versions(SupportedProtocolVersions::legacy_only());
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        client.init().await.expect("Failed to initialize");

        (client, server_handle)
    }

    // Test that a ClientHandler implementation receives notifications sent
    // by the server.
    #[tokio::test]
    async fn test_client_receives_server_notification() {
        // Custom client connection that records notifications
        struct NotifClientHandler {
            tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        }

        #[async_trait::async_trait]
        impl ClientHandlerTrait for NotifClientHandler {
            async fn notification(
                &self,
                _context: &ClientCtxType,
                notification: ServerNotification,
            ) -> Result<()> {
                if matches!(
                    notification,
                    ServerNotification::ToolListChanged { _meta: _ }
                ) {
                    let mut tx_guard = self.tx.lock().await;
                    if let Some(tx) = tx_guard.take() {
                        tx.send(()).ok();
                    }
                }
                Ok(())
            }
        }

        // Server handler that advertises tools capability (with list_changed)
        #[derive(Debug, Default)]
        struct DummyServerHandler;

        #[async_trait::async_trait]
        impl ServerHandlerTrait for DummyServerHandler {
            async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
                // Return capabilities that include tools with list_changed
                Ok(ServerDescription::new("test-server")
                    .with_version("1.0.0")
                    .with_tools_list_changed())
            }
        }

        // Channel to signal when notification is received
        let (tx_notif, rx_notif) = oneshot::channel::<()>();

        // Create transport pair
        let (client_transport, server_transport) = TestTransport::create_pair();

        // Start server - capabilities come from handler's initialize response
        let server = Server::new(DummyServerHandler::default);
        let server_handle = ServerHandle::from_transport(server, server_transport)
            .await
            .expect("Failed to start server");

        // Create client with notif handler
        let mut client = Client::new("test-client", "1.0.0")
            .with_protocol_versions(SupportedProtocolVersions::legacy_only())
            .with_handler(NotifClientHandler {
                tx: Arc::new(Mutex::new(Some(tx_notif))),
            });

        // Connect and initialize
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        client.init().await.expect("Failed to initialize");

        // Send server notification
        server_handle.send_server_notification(&ServerNotification::tool_list_changed());

        // Wait for notification to be received
        timeout(Duration::from_secs(1), rx_notif)
            .await
            .expect("Notification not received")
            .expect("Receiver dropped");
    }

    /// Ensure notifications are not forwarded when the server lacks the
    /// corresponding capability.
    #[tokio::test]
    async fn test_server_notification_filtered_without_capability() {
        struct NotifClientHandler {
            tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        }

        #[async_trait::async_trait]
        impl ClientHandlerTrait for NotifClientHandler {
            async fn notification(
                &self,
                _context: &ClientCtxType,
                _notification: ServerNotification,
            ) -> Result<()> {
                let mut tx_guard = self.tx.lock().await;
                if let Some(tx) = tx_guard.take() {
                    tx.send(()).ok();
                }
                Ok(())
            }
        }

        #[derive(Debug, Default)]
        struct DummyServerHandler;

        #[async_trait::async_trait]
        impl ServerHandlerTrait for DummyServerHandler {
            async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
                Ok(ServerDescription::new("test-server"))
            }
        }

        let (tx_notif, rx_notif) = oneshot::channel::<()>();

        let (client_transport, server_transport) = TestTransport::create_pair();

        // Start server without tools capability
        let server = Server::new(DummyServerHandler::default);
        let server_handle = ServerHandle::from_transport(server, server_transport)
            .await
            .expect("Failed to start server");

        let mut client = Client::new("test-client", "1.0.0")
            .with_protocol_versions(SupportedProtocolVersions::legacy_only())
            .with_handler(NotifClientHandler {
                tx: Arc::new(Mutex::new(Some(tx_notif))),
            });

        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        client.init().await.expect("Failed to initialize");

        server_handle.send_server_notification(&ServerNotification::tool_list_changed());

        let res = timeout(Duration::from_millis(200), rx_notif).await;
        assert!(res.is_err(), "Notification should be filtered");
    }

    // Test that a ServerHandler implementation receives notifications sent
    // by the client.
    #[tokio::test]
    async fn test_server_receives_client_notification() {
        // Server connection that records notification
        #[derive(Debug, Default)]
        struct NotifyServerHandler {
            tx: Arc<StdMutex<Option<oneshot::Sender<()>>>>,
        }

        #[async_trait::async_trait]
        impl ServerHandlerTrait for NotifyServerHandler {
            async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
                Ok(ServerDescription::new("test-server").with_version("1.0.0"))
            }

            async fn notification(
                &self,
                _context: &ServerCtx,
                notification: ClientNotification,
            ) -> Result<()> {
                if matches!(notification, ClientNotification::Initialized { _meta: _ }) {
                    let maybe_tx = self.tx.lock().unwrap().take();
                    if let Some(tx) = maybe_tx {
                        tx.send(()).ok();
                    }
                }
                Ok(())
            }
        }

        // Client connection that sends a notification on connect
        #[derive(Clone)]
        struct NotifyClientHandler;

        #[async_trait::async_trait]
        impl ClientHandlerTrait for NotifyClientHandler {
            async fn on_connect(&self, context: &ClientCtxType) -> Result<()> {
                context.notify(ClientNotification::initialized())?;
                Ok(())
            }
        }

        // Channel to notify when server receives notification
        let (tx_notif, rx_notif) = oneshot::channel();

        // Create transport pair
        let (client_transport, server_transport) = TestTransport::create_pair();

        let shared_tx: Arc<StdMutex<Option<oneshot::Sender<()>>>> =
            Arc::new(StdMutex::new(Some(tx_notif)));

        // Start server with notif connection
        let server = {
            let tx_clone = shared_tx.clone();
            Server::new(move || NotifyServerHandler {
                tx: tx_clone.clone(),
            })
        };
        let server_handle = ServerHandle::from_transport(server, server_transport)
            .await
            .expect("Failed to start server");

        // Create client with notifier connection
        let mut client = Client::new("test-client", "1.0.0")
            .with_protocol_versions(SupportedProtocolVersions::legacy_only())
            .with_handler(NotifyClientHandler);

        // Connect and initialize
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        client.init().await.expect("Failed to initialize");

        // Wait for server to receive notification
        timeout(Duration::from_secs(1), rx_notif)
            .await
            .expect("Server did not receive notification")
            .expect("Receiver dropped");
        drop(server_handle);
    }

    #[test]
    fn test_client_creation() {
        let client = Client::new("test-client", "1.0.0");
        assert_eq!(client.name, "test-client");
        assert_eq!(client.version, "1.0.0");
    }

    #[tokio::test]
    async fn test_client_ping_server() {
        let (client, _server) = setup_client_server().await;
        client.ping().await.expect("Ping failed");
    }

    #[tokio::test]
    async fn request_handle_exposes_id_and_waits_for_response() {
        let (client, _server) = setup_client_server().await;

        let handle: ClientRequestHandle<EmptyResult> = client
            .request_handle(ClientRequest::ping())
            .await
            .expect("request handle");
        let request_id = handle.request_id().to_string();
        let result = client.wait_cancellable(handle, pending()).await;

        assert!(result.is_ok());
        assert!(!request_id.is_empty());
    }

    #[tokio::test]
    async fn wait_cancellable_returns_cancelled_when_cancel_future_wins() {
        let (client_transport, _server_transport) = TestTransport::create_pair();
        let mut client = Client::new("test", "1.0");
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        let handle: ClientRequestHandle<EmptyResult> = client
            .request_handle(ClientRequest::ping())
            .await
            .expect("request handle");
        let request_id = handle.request_id().to_string();

        let result = client.wait_cancellable(handle, async {}).await;

        assert!(matches!(result, Err(Error::Cancelled { request_id: id }) if id == request_id));
    }

    #[tokio::test]
    async fn test_multiple_client_pings() {
        let (client, _server) = setup_client_server().await;
        for i in 0..20 {
            client
                .ping()
                .await
                .unwrap_or_else(|_| panic!("Ping {i} failed"));
        }
    }

    #[tokio::test]
    async fn test_ping_performance() {
        let (client, _server) = setup_client_server().await;

        let start = Instant::now();
        let num_pings = 50;
        for _ in 0..num_pings {
            client.ping().await.expect("Ping failed");
        }

        let duration = start.elapsed();
        let pings_per_second = num_pings as f64 / duration.as_secs_f64();
        println!(
            "Client->Server: {num_pings} pings in {duration:?} ({pings_per_second:.1} pings/sec)"
        );
        assert!(
            pings_per_second > 50.0,
            "Too slow: {pings_per_second:.1} pings/sec"
        );
    }

    #[tokio::test]
    async fn test_connect_stream() {
        // Create a minimal test connection
        #[derive(Debug, Default)]
        struct TestStreamHandler;

        #[async_trait::async_trait]
        impl ServerHandlerTrait for TestStreamHandler {
            async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
                Ok(ServerDescription::new("test-server")
                    .with_version("1.0.0")
                    .with_tools_list_changed())
            }
        }

        // Create a pair of duplex streams for testing
        let (client_reader, server_writer) = duplex(8192);
        let (server_reader, client_writer) = duplex(8192);

        // Create server - capabilities come from handler's initialize response
        let server = Server::new(TestStreamHandler::default);

        // Create server transport from the streams
        let server_duplex = GenericDuplex::new(server_reader, server_writer);
        let server_transport = Box::new(StreamTransport::new(server_duplex));

        let _server_handle = ServerHandle::from_transport(server, server_transport)
            .await
            .expect("Failed to start server");

        // Create and connect client using connect_stream
        let mut client = Client::new("test-client", "1.0.0");
        let result = client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("Failed to connect client");

        assert_eq!(result.server_info.as_ref().unwrap().name, "test-server");

        // Test that we can ping
        client.ping().await.expect("Ping failed");
    }

    #[tokio::test]
    async fn test_connect_process() {
        // This test would require an actual MCP server binary to spawn
        // For now, we'll just test that the API compiles and handles errors
        // correctly

        let mut client = Client::new("test-client", "1.0.0");

        // Try to spawn a non-existent process
        let cmd = Command::new("non-existent-mcp-server");
        let result = client.connect_process(cmd).await;

        // Should fail with a transport error
        assert!(result.is_err());
        if let Err(Error::Transport(msg)) = result {
            assert!(msg.contains("Failed to spawn process"));
        } else {
            panic!("Expected Transport error");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_child_initializes_pre_spawned_process() {
        let response = r#"{"jsonrpc":"2.0","id":"req-1","result":{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"child-server","version":"1.0.0"}}}"#;
        let script =
            format!("read _request; printf '%s\\n' '{response}'; read _initialized; sleep 30");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = command.spawn().expect("spawn child fixture");
        let mut client = Client::new("test-client", "1.0.0")
            .with_protocol_versions(SupportedProtocolVersions::legacy_only());

        let mut server = client
            .connect_child(child)
            .await
            .expect("connect pre-spawned child");

        assert_eq!(
            server.server.server_info.as_ref().unwrap().name,
            "child-server"
        );
        server.process.kill().await.expect("kill child fixture");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_child_rejects_missing_pipes() {
        let child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .expect("spawn child without pipes");
        let mut client = Client::new("test-client", "1.0.0");

        let error = match client.connect_child(child).await {
            Ok(_) => panic!("missing pipes must fail"),
            Err(error) => error,
        };

        assert!(matches!(error, Error::Transport(message) if message.contains("stdin")));
    }

    #[tokio::test]
    async fn test_reconnect_works() {
        // Create a minimal test connection
        #[derive(Debug, Default)]
        struct TestConnection;

        #[async_trait::async_trait]
        impl ServerHandlerTrait for TestConnection {
            async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
                Ok(ServerDescription::new("test-server").with_version("1.0.0"))
            }
        }

        // Test that we can connect multiple times (e.g., after disconnect)
        let (mut client, server1) = setup_client_server().await;

        // First connection is already established by setup_client_server
        client.ping().await.expect("First ping failed");

        // Drop the first server to simulate disconnect
        drop(server1);

        // Wait a bit for the connection to close
        sleep(Duration::from_millis(100)).await;

        // Now create a new server and reconnect
        let (client_transport, server_transport) = TestTransport::create_pair();

        // Create a new test server
        let server = Server::new(TestConnection::default);
        let _server2 = ServerHandle::from_transport(server, server_transport)
            .await
            .expect("Failed to start second server");

        // Reconnect the client
        client
            .connect(client_transport)
            .await
            .expect("Reconnect failed");

        // Initialize and test the new connection
        client.init().await.expect("Re-initialize failed");
        client.ping().await.expect("Ping after reconnect failed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_modern_only_probe_times_out_as_a_request() {
        // Without a legacy fallback, a silent server is a timeout, not a
        // legacy server.
        let (client_transport, _server_transport) = TestTransport::create_pair();
        let mut client = Client::new("test", "1.0")
            .with_protocol_versions(SupportedProtocolVersions::modern_only())
            .with_request_timeout(Duration::from_millis(100));
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");
        let result = client.init().await;
        assert!(matches!(result, Err(Error::Timeout { .. })), "{result:?}");
    }

    #[tokio::test]
    async fn test_request_timeout() {
        let (client_transport, _server_transport) = TestTransport::create_pair();

        let mut client =
            Client::new("test", "1.0").with_request_timeout(Duration::from_millis(100));

        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        // init() sends initialize request.
        // Since server transport is not read, it won't respond.
        // So it should timeout after 100ms.
        let result = client.init().await;

        assert!(result.is_err());
        match result {
            Err(Error::Timeout { .. }) => {}
            _ => panic!("Expected timeout error, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn request_without_timeout_waits_past_the_default_deadline() {
        let (client_transport, _server_transport) = TestTransport::create_pair();

        let mut client = Client::new("test", "1.0").without_request_timeout();

        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        // The server transport is never read, so `initialize` has no response.
        // A bounded client would fail here; this one must still be
        // waiting.
        let result = timeout(Duration::from_millis(300), client.init()).await;

        assert!(result.is_err(), "expected the request to still be pending");
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_transport_ends_a_request_at_its_deadline() {
        // The server never reads, and the buffer of its transport is smaller
        // than one request, so the send of the request blocks.
        let (client_stream, _server_stream) = duplex(16);
        let mut client = Client::new("test", "1.0");
        client
            .connect(Box::new(StreamTransport::new(client_stream)))
            .await
            .expect("Failed to connect");

        let result = timeout(
            Duration::from_secs(60),
            client
                .request_with_timeout::<EmptyResult>(ClientRequest::ping(), Duration::from_secs(1)),
        )
        .await
        .expect("the deadline ends a blocked send");
        assert!(
            matches!(
                result,
                Err(Error::Timeout {
                    timeout_ms: 1000,
                    ..
                })
            ),
            "Expected timeout error, got {result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_handle_keeps_the_deadline_that_started_at_its_send() {
        // The server transport is never read, so the request has no response.
        let (client_transport, _server_transport) = TestTransport::create_pair();
        let mut client = Client::new("test", "1.0");
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");
        let handle: ClientRequestHandle<EmptyResult> = client
            .request_handle_with_timeout(ClientRequest::ping(), Duration::from_secs(10))
            .await
            .expect("request handle");

        // The deadline passes before the caller first polls the response.
        sleep(Duration::from_secs(11)).await;
        let (_, pending) = handle.into_parts();
        let result = timeout(Duration::from_secs(1), pending)
            .await
            .expect("the deadline passed before the first poll");
        assert!(
            matches!(
                result,
                Err(Error::Timeout {
                    timeout_ms: 10_000,
                    ..
                })
            ),
            "Expected timeout error, got {result:?}"
        );
    }

    #[tokio::test]
    async fn a_handler_client_takes_a_timeout_after_the_connect() {
        let (client_transport, _server_transport) = TestTransport::create_pair();
        let mut client = Client::new("test", "1.0")
            .with_handler(())
            .without_request_timeout();
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");

        // The server transport is never read, so `initialize` has no response,
        // and the deadline set after the connect ends the wait.
        let mut client = client.with_request_timeout(Duration::from_millis(100));
        let result = timeout(Duration::from_secs(5), client.init())
            .await
            .expect("the request deadline ends the wait");
        assert!(
            matches!(result, Err(Error::Timeout { .. })),
            "Expected timeout error, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_call_tool_json_error() {
        #[derive(Debug, Default)]
        struct ErrorConnection;

        #[async_trait::async_trait]
        impl ServerHandlerTrait for ErrorConnection {
            async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
                Ok(ServerDescription::new("test-server").with_version("1.0.0"))
            }

            async fn call_tool(
                &self,
                _context: &ServerCtx,
                name: String,
                _arguments: Option<crate::Arguments>,
            ) -> Result<CallToolResponse> {
                if name == "fail" {
                    // Return a tool error (isError: true) with structured
                    // content
                    Ok(CallToolResponse::Result(CallToolResult::error(
                        "ERR",
                        "Tool failed details",
                    )))
                } else if name == "sidecar" {
                    Ok(CallToolResponse::Result(
                        CallToolResult::new()
                            .with_content(ContentBlock::image("AA==", "image/png"))
                            .with_text_content(r#"{"answer":42}"#)
                            .with_content(ContentBlock::audio("AA==", "audio/wav")),
                    ))
                } else if name == "structured" {
                    Ok(CallToolResponse::Result(
                        CallToolResult::new()
                            .with_structured_content(serde_json::json!({"answer": 42})),
                    ))
                } else {
                    Ok(CallToolResponse::Result(
                        CallToolResult::new().with_text_content("{}"),
                    ))
                }
            }
        }

        let (client_transport, server_transport) = TestTransport::create_pair();
        let server = Server::new(ErrorConnection::default);
        let _server_handle = ServerHandle::from_transport(server, server_transport)
            .await
            .expect("Failed to start server");

        let mut client = Client::new("test-client", "1.0.0");
        client
            .connect(client_transport)
            .await
            .expect("Failed to connect");
        client.init().await.expect("Failed to initialize");

        let sidecar: serde_json::Value = client.call_tool_json("sidecar", ()).await.unwrap();
        assert_eq!(sidecar, serde_json::json!({"answer": 42}));

        let structured: serde_json::Value =
            client.call_tool_structured("structured", ()).await.unwrap();
        assert_eq!(structured, serde_json::json!({"answer": 42}));

        // Call the failing tool
        let result: Result<serde_json::Value> = client.call_tool_json("fail", ()).await;

        match result {
            Err(Error::ToolExecutionFailed { tool, message }) => {
                assert_eq!(tool, "fail");
                // The message should come from the structured content since
                // text is empty
                assert!(message.contains("Tool failed details"));
            }
            _ => panic!("Expected ToolExecutionFailed, got {:?}", result),
        }
    }
}
