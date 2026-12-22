use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex as StdMutex},
};
#[cfg(unix)]
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use futures::{SinkExt, StreamExt, future::try_join_all};
use serde::de::DeserializeOwned;
use serde_json::Value;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, ToSocketAddrs},
    runtime::Builder,
    sync::{Mutex, OnceCell, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::{
    Error, Result, StateBinding,
    connection::ServerHandler,
    context::ServerCtx,
    custom,
    era::{self, LegacySession, RequestContext, Routed},
    input::{Current, Event, HeldTable},
    jsonrpc::{
        create_jsonrpc_notification, jsonrpc_response_in, params_object, parse_typed_notification,
        parse_typed_request,
    },
    request_handler::RequestHandler,
    schema::*,
    subscriptions::{self, SubscriptionHub, SubscriptionSink},
    tasks::missing_tasks_extension,
    transport::{GenericDuplex, StdioTransport, StreamTransport, Transport},
};

/// Fan-out delivering a server notification to every active session.
pub type NotificationFanout = Box<dyn Fn(&ServerNotification) + Send + Sync>;

/// Factory invoked once per connection to create its handler.
type HandlerFactory = Arc<dyn Fn() -> Box<dyn ServerHandler> + Send + Sync>;

/// Maximum number of queued outbound server notifications before backpressure
/// applies.
const SERVER_NOTIFICATION_BUFFER: usize = 64;
/// Maximum number of queued server responses before request handlers
/// backpressure.
const SERVER_RESPONSE_BUFFER: usize = 64;

/// MCP Server implementation
///
/// A clone shares the handler factory, so each transport can serve many
/// connections from one configured server.
#[derive(Clone)]
pub struct Server {
    /// Factory for creating per-connection handlers.
    connection_factory: HandlerFactory,
    /// MCP protocol versions in server preference order.
    protocol_versions: SupportedProtocolVersions,
    /// The cache hints of a cacheable modern result that sets none.
    cache: CacheHints,
}

impl Server {
    /// Create a new server with a handler factory.
    ///
    /// The factory function is called once for each incoming connection,
    /// allowing each connection to have its own handler instance with
    /// independent state.
    ///
    /// Server capabilities are specified by returning them from the handler's
    /// [`ServerHandler::describe`] method. This makes the handler the single
    /// source of truth for what the server advertises to clients, in both
    /// eras.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use tmcp::{Server, ServerHandler, ServerCtx, Result};
    /// use tmcp::schema::ServerDescription;
    ///
    /// struct MyHandler;
    ///
    /// #[async_trait::async_trait]
    /// impl ServerHandler for MyHandler {
    ///     async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
    ///         Ok(ServerDescription::new("my-server")
    ///             .with_version("1.0.0")
    ///             .with_tools(None)
    ///             .with_prompts(Some(true))
    ///             .with_instructions("A helpful MCP server"))
    ///     }
    /// }
    ///
    /// let server = Server::new(|| MyHandler);
    /// server.serve_stdio().await?;
    /// ```
    pub fn new<C, G>(factory: G) -> Self
    where
        C: ServerHandler + 'static,
        G: Fn() -> C + Send + Sync + 'static,
    {
        Self {
            connection_factory: Arc::new(move || Box::new(factory()) as Box<dyn ServerHandler>),
            protocol_versions: SupportedProtocolVersions::default(),
            cache: CacheHints::default(),
        }
    }

    /// Replace the MCP protocol versions accepted by this server.
    pub fn with_protocol_versions(mut self, versions: SupportedProtocolVersions) -> Self {
        self.protocol_versions = versions;
        self
    }

    /// Set the cache hints of the cacheable modern results that set none:
    /// `server/discover`, the lists, and `resources/read`.
    ///
    /// The default is `ttlMs: 0` and `cacheScope: "private"`, which is always
    /// safe. A result sets its own hints with its `with_cache` builder. Give a
    /// list the same scope on every page. A legacy result carries no hints.
    pub fn with_cache_hints(mut self, hints: CacheHints) -> Self {
        self.cache = hints;
        self
    }

    /// Serve a single connection using the provided transport
    /// This is a convenience method that starts the server and waits for
    /// completion
    pub(crate) async fn serve(self, transport: Box<dyn Transport>) -> Result<()> {
        let handle = ServerHandle::new(self, transport).await?;
        handle.join().await
    }

    /// Serve connections from stdin/stdout.
    ///
    /// This is a convenience method for the common stdio use case.
    ///
    /// `stdout` is reserved for JSON-RPC traffic while this server is running.
    /// Do not print human logs to `stdout` or install a tracing/logging
    /// subscriber that writes there; route diagnostics to `stderr`, a file,
    /// or another sink instead.
    pub async fn serve_stdio(self) -> Result<()> {
        let transport = Box::new(StdioTransport);
        self.serve(transport).await
    }

    /// Serve connections from stdin/stdout using an internal Tokio runtime.
    ///
    /// This is a convenience for binaries that aren't already running within a
    /// Tokio runtime.
    pub fn serve_stdio_blocking(self) -> Result<()> {
        let rt = Builder::new_multi_thread().enable_all().build()?;
        rt.block_on(self.serve_stdio())
    }

    /// Serve using generic AsyncRead and AsyncWrite streams
    /// This is a convenience method that creates a StreamTransport from the
    /// provided streams
    pub async fn serve_stream<R, W>(self, reader: R, writer: W) -> Result<()>
    where
        R: AsyncRead + Send + Sync + Unpin + 'static,
        W: AsyncWrite + Send + Sync + Unpin + 'static,
    {
        let duplex = GenericDuplex::new(reader, writer);
        let transport = Box::new(StreamTransport::new(duplex));
        self.serve(transport).await
    }

    /// Serve TCP connections by accepting them in a loop
    ///
    /// Returns a [`TcpServerHandle`] that can be used to stop accepting new
    /// connections. Existing connections will continue until they complete
    /// or their clients disconnect.
    pub async fn serve_tcp(self, addr: impl ToSocketAddrs) -> Result<TcpServerHandle> {
        let listener = TcpListener::bind(addr).await?;
        let bound_addr = listener.local_addr()?;
        info!("MCP server listening on {}", bound_addr);

        // Create shutdown token for coordinating shutdown
        let shutdown_token = CancellationToken::new();
        let shutdown_token_loop = shutdown_token.clone();

        // Spawn the accept loop
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    // Check for shutdown signal
                    _ = shutdown_token_loop.cancelled() => {
                        info!("TCP server shutting down");
                        break;
                    }
                    // Accept new connections
                    result = listener.accept() => {
                        match result {
                            Ok((stream, peer_addr)) => {
                                info!("New connection from {}", peer_addr);

                                Self::spawn_connection(
                                    self.clone(),
                                    stream,
                                    peer_addr.to_string(),
                                );
                            }
                            Err(e) => {
                                error!("Failed to accept connection: {}", e);
                            }
                        }
                    }
                }
            }
        });

        Ok(TcpServerHandle {
            handle,
            shutdown_token,
            bound_addr,
        })
    }

    /// Serve Unix domain socket connections at `path` by accepting them in a
    /// loop.
    ///
    /// The server binds a new socket file at `path`, which must not exist, and
    /// gives it mode 0600, so that only its owner can connect. A socket in a
    /// directory that only the owner can enter closes the window between the
    /// bind and the mode change. The returned [`UnixServerHandle`] stops the
    /// accept loop and removes the socket file.
    #[cfg(unix)]
    pub async fn serve_unix(self, path: impl AsRef<Path>) -> Result<UnixServerHandle> {
        let path = path.as_ref().to_path_buf();
        let listener = UnixListener::bind(&path)?;
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            drop(listener);
            remove_socket_file(&path)?;
            return Err(error.into());
        }
        info!("MCP server listening on {}", path.display());

        let shutdown_token = CancellationToken::new();
        let shutdown_token_loop = shutdown_token.clone();
        let socket_name = path.display().to_string();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_token_loop.cancelled() => {
                        info!("Unix socket server shutting down");
                        break;
                    }
                    result = listener.accept() => {
                        match result {
                            Ok((stream, _peer)) => {
                                info!("New connection on {}", socket_name);
                                Self::spawn_connection(
                                    self.clone(),
                                    stream,
                                    socket_name.clone(),
                                );
                            }
                            Err(e) => {
                                error!("Failed to accept connection: {}", e);
                            }
                        }
                    }
                }
            }
        });

        Ok(UnixServerHandle {
            handle,
            shutdown_token,
            path,
        })
    }

    /// Serve one accepted connection in a task of its own.
    fn spawn_connection<S>(server: Self, stream: S, peer: String)
    where
        S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
    {
        tokio::spawn(async move {
            let transport = Box::new(StreamTransport::new(stream));
            match server.serve(transport).await {
                Ok(()) => info!("Connection from {} closed", peer),
                Err(e) => error!("Error handling connection from {}: {}", peer, e),
            }
        });
    }
}

/// Remove a socket file, tolerating one that is already gone.
#[cfg(unix)]
fn remove_socket_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Handle for controlling a running MCP server instance
pub struct ServerHandle {
    /// Join handle for the server task.
    handle: JoinHandle<()>,
    /// Sender for outbound server notifications.
    notification_tx: mpsc::Sender<ServerNotification>,
    /// Token used to signal shutdown to the server loop.
    shutdown_token: CancellationToken,
    /// The bound listener address, when the server is bound to a network port.
    ///
    /// `None` for stdio and stream transports, which have no socket address.
    pub bound_addr: Option<String>,
    /// Public HTTP endpoint path, when the server is exposed over HTTP.
    endpoint_path: Option<String>,
    /// Notification fan-out override used by multi-session (HTTP) listeners.
    ///
    /// When set, `send_server_notification` delegates here instead of the
    /// single-connection notification channel.
    fanout: Option<NotificationFanout>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        // An abandoned handle must not leak its connection loop.
        self.shutdown_token.cancel();
    }
}

impl ServerHandle {
    /// Start serving connections using the provided transport, returning a
    /// handle for runtime operations
    pub(crate) async fn new(server: Server, mut transport: Box<dyn Transport>) -> Result<Self> {
        transport.connect().await?;
        let remote_addr = transport.remote_addr();
        let stream = transport.framed()?;
        let (sink_tx, mut stream_rx) = stream.split();

        info!("MCP server started");
        let (notification_tx, mut notification_rx) = mpsc::channel(SERVER_NOTIFICATION_BUFFER);

        // Single ordered queue for loop-transmitted traffic: request responses
        // (None marks a suppressed response) and gated notifications, in FIFO
        // order so a notification emitted before a response is sent before it.
        let (outbound_tx, mut outbound_rx) =
            mpsc::channel::<Option<JSONRPCMessage>>(SERVER_RESPONSE_BUFFER);

        // Wrap the sink in an Arc<Mutex> for sharing
        let sink_tx = Arc::new(Mutex::new(sink_tx));

        // Control queue for the cancellation notices of abandoned custom
        // requests. It shares no capacity with the bounded queues, so a full
        // queue cannot drop a notice.
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<RequestId>();

        // Clone notification_tx for the handle
        let notification_tx_handle = notification_tx.clone();

        // Create connection instance wrapped in Arc for shared access
        let connection: Arc<dyn ServerHandler> = Arc::from((server.connection_factory)());
        let dispatch = Arc::new(Dispatch::new(&server));

        // Create a single ServerCtx instance that will be used throughout the
        // connection
        let server_ctx = ServerCtx::connected(notification_tx, sink_tx.clone(), cancel_tx);

        // Create shutdown token for coordinating shutdown
        let shutdown_token = CancellationToken::new();
        let shutdown_token_task = shutdown_token.clone();

        // The state of a legacy connection, from its initialize handshake.
        // It gates the notifications of the connection; a connection without
        // it sends only request-scoped notifications.
        let mut legacy: Option<Arc<LegacySession>> = None;

        // Whether on_connect has run: after the legacy handshake, or before
        // the first modern request.
        let mut connected = false;
        let mut client_disconnected = false;
        // Only the loop can retire a request. A finished handler may still
        // be waiting to enqueue its response when the client closes input.
        let mut in_flight_requests = 0_usize;

        // Start the main server loop in a background task
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    // Check for shutdown signal
                    _ = shutdown_token_task.cancelled() => {
                        info!("Server received shutdown signal");
                        server_ctx.shutdown_requests();
                        break;
                    }
                    // Handle incoming messages from client
                    result = stream_rx.next(), if !client_disconnected => {
                        match result {
                            Some(Ok(incoming)) => {
                                let context = server_ctx.with_extensions(incoming.extensions);
                                match incoming.message {
                                    JSONRPCMessage::Request(request) => {
                                        let routed = era::route(
                                            &request,
                                            legacy.as_deref(),
                                            &dispatch.versions,
                                        );
                                        let immediate = match routed {
                                            Ok(Routed::Initialize) => {
                                                let (response, session) = if legacy.is_some() {
                                                    // Re-initialization is a protocol error.
                                                    (reinitialize_error_response(request.id), None)
                                                } else {
                                                    legacy_initialize(
                                                        connection.as_ref(),
                                                        request,
                                                        &context,
                                                        &dispatch.versions,
                                                    )
                                                    .await
                                                };
                                                if let Some(session) = session {
                                                    legacy = Some(Arc::new(session));
                                                    if !connected {
                                                        connected = true;
                                                        if let Err(e) = connection.on_connect(&context, &remote_addr).await {
                                                            error!("Error during on_connect: {}", e);
                                                            break;
                                                        }
                                                    }
                                                }
                                                Some(response)
                                            }
                                            Ok(Routed::Request(request_context)) => {
                                                if !connected && request_context.era() == Era::Modern {
                                                    connected = true;
                                                    if let Err(e) = connection.on_connect(&context, &remote_addr).await {
                                                        error!("Error during on_connect: {}", e);
                                                        break;
                                                    }
                                                }
                                                if let Some(session) = &legacy {
                                                    record_legacy_level(session, &request);
                                                }
                                                in_flight_requests += 1;
                                                spawn_request_handler(
                                                    &connection,
                                                    request,
                                                    outbound_tx.clone(),
                                                    &context.with_request_context(*request_context),
                                                    &dispatch,
                                                );
                                                None
                                            }
                                            Err(error) => {
                                                let era = request_era(&request);
                                                Some(JSONRPCMessage::Response(jsonrpc_response_in::<()>(
                                                    era,
                                                    request.id,
                                                    Err(error),
                                                )))
                                            }
                                        };
                                        if let Some(response) = immediate {
                                            let mut sink = sink_tx.lock().await;
                                            if let Err(e) = sink.send(response).await {
                                                error!("Error sending response: {}", e);
                                                break;
                                            }
                                        }
                                    }
                                    JSONRPCMessage::Response(response) => {
                                        let response_id = match &response {
                                            JSONRPCResponse::Result(result) => {
                                                Some(result.id.clone())
                                            }
                                            JSONRPCResponse::Error(error) => error.id.clone(),
                                        };
                                        tracing::info!(
                                            "Server received response from client: {:?}",
                                            response_id
                                        );
                                        context.handle_client_response(response).await;
                                    }
                                    JSONRPCMessage::Notification(notification) => {
                                        if let Err(e) = handle_notification(
                                            connection.as_ref(),
                                            notification,
                                            &context,
                                        )
                                        .await
                                        {
                                            error!("Error handling notification: {}", e);
                                        }
                                    }
                                }
                            }
                            // A malformed line was consumed by the codec; answer
                            // with a JSON-RPC parse error and keep the connection.
                            Some(Err(Error::JsonParse { message })) => {
                                warn!("Malformed JSON-RPC message: {}", message);
                                let mut sink = sink_tx.lock().await;
                                if let Err(e) = sink.send(parse_error_response()).await {
                                    error!("Error sending parse error response: {}", e);
                                    server_ctx.shutdown_requests();
                                    break;
                                }
                            }
                            Some(Err(e)) => {
                                error!("Error reading message: {}", e);
                                server_ctx.shutdown_requests();
                                break;
                            }
                            None => {
                                info!("Client disconnected");
                                server_ctx.shutdown_requests();
                                client_disconnected = true;
                            }
                        }
                    }

                    // Forward each permitted notification as it arrives.
                    Some(notification) = notification_rx.recv() => {
                        let messages = route_notification(legacy.as_deref(), &dispatch.hub, &notification);
                        let mut sink = sink_tx.lock().await;
                        let mut failed = false;
                        for message in messages {
                            if let Err(e) = sink.send(message).await {
                                error!("Error sending notification to client: {}", e);
                                failed = true;
                                break;
                            }
                        }
                        if failed {
                            server_ctx.shutdown_requests();
                            break;
                        }
                    }

                    // Both a response and a cancellation marker finish one
                    // request. Notifications share the queue, but have no request.
                    // The notifications that a handler emitted before its
                    // response go first, so a client sees them in order.
                    Some(item) = outbound_rx.recv() => {
                        if matches!(&item, Some(JSONRPCMessage::Response(_)) | None) {
                            in_flight_requests -= 1;
                        }
                        let mut sink = sink_tx.lock().await;
                        let mut failed = false;
                        'drain: while let Ok(notification) = notification_rx.try_recv() {
                            for message in route_notification(legacy.as_deref(), &dispatch.hub, &notification) {
                                if let Err(e) = sink.send(message).await {
                                    error!("Error sending notification to client: {}", e);
                                    failed = true;
                                    break 'drain;
                                }
                            }
                        }
                        if !failed && let Some(message) = item
                            && let Err(e) = sink.send(message).await
                        {
                            error!("Error sending response to client: {}", e);
                            failed = true;
                        }
                        if failed {
                            server_ctx.shutdown_requests();
                            break;
                        }
                    }

                    // Tell the client about each custom request that the
                    // server abandoned.
                    Some(request_id) = cancel_rx.recv() => {
                        let mut sink = sink_tx.lock().await;
                        if let Err(e) = sink.send(cancellation_notice(request_id)).await {
                            error!("Error sending cancellation to client: {}", e);
                            server_ctx.shutdown_requests();
                            break;
                        }
                    }
                }

                if client_disconnected
                    && in_flight_requests == 0
                    && outbound_rx.is_empty()
                    && cancel_rx.is_empty()
                {
                    break;
                }
            }

            // Cover every exit, including initialization and write failures.
            server_ctx.shutdown_requests();

            // Clean up connection
            if let Err(e) = connection.on_shutdown().await {
                error!("Error during server shutdown: {}", e);
            }

            info!("MCP server stopped");
        });

        Ok(Self {
            handle,
            notification_tx: notification_tx_handle,
            shutdown_token,
            bound_addr: None,
            endpoint_path: None,
            fanout: None,
        })
    }

    /// Create a handle for a multi-session listener (HTTP).
    ///
    /// `task` keeps the listener alive for `join`; `shutdown_token` stops the
    /// listener and all of its sessions; `fanout` delivers server
    /// notifications to every active session.
    ///
    /// A hook for the HTTP transport of `tmcp-http`. Not a stable API.
    #[doc(hidden)]
    pub fn listener(
        task: JoinHandle<()>,
        shutdown_token: CancellationToken,
        fanout: NotificationFanout,
    ) -> Self {
        // The notification channel is unused when fanout is set; sessions own
        // their own channels.
        let (notification_tx, _notification_rx) = mpsc::channel(1);
        Self {
            handle: task,
            notification_tx,
            shutdown_token,
            bound_addr: None,
            endpoint_path: None,
            fanout: Some(fanout),
        }
    }

    /// Signal the server loop to stop without consuming the handle.
    ///
    /// A hook for the HTTP transport of `tmcp-http`. Not a stable API.
    #[doc(hidden)]
    pub fn signal_stop(&self) {
        self.shutdown_token.cancel();
    }

    /// Record the HTTP endpoint of a listener: its bound address, when it
    /// listens itself, and its normalized endpoint path.
    ///
    /// A hook for the HTTP transport of `tmcp-http`. Not a stable API.
    #[doc(hidden)]
    pub fn set_http_endpoint(&mut self, bound_addr: Option<String>, endpoint_path: String) {
        if bound_addr.is_some() {
            self.bound_addr = bound_addr;
        }
        self.endpoint_path = Some(endpoint_path);
    }

    /// Create a ServerHandle using generic AsyncRead and AsyncWrite streams
    /// This is a convenience method that creates a StreamTransport from the
    /// provided streams
    pub async fn from_stream<R, W>(server: Server, reader: R, writer: W) -> Result<Self>
    where
        R: AsyncRead + Send + Sync + Unpin + 'static,
        W: AsyncWrite + Send + Sync + Unpin + 'static,
    {
        let duplex = GenericDuplex::new(reader, writer);
        let transport = Box::new(StreamTransport::new(duplex));
        Self::new(server, transport).await
    }

    /// Create a ServerHandle from a transport
    /// This allows using any transport implementation
    pub async fn from_transport(server: Server, transport: Box<dyn Transport>) -> Result<Self> {
        Self::new(server, transport).await
    }

    /// Stop the server and wait for the background task to finish.
    pub async fn stop(self) -> Result<()> {
        // Signal shutdown
        self.shutdown_token.cancel();

        self.join().await
    }

    /// Wait for the server task to finish without signaling shutdown.
    pub async fn join(mut self) -> Result<()> {
        (&mut self.handle)
            .await
            .map_err(|e| Error::InternalError(format!("Server task failed: {e}")))?;
        Ok(())
    }

    /// Return the externally reachable endpoint address, including any HTTP
    /// path.
    #[must_use]
    pub fn endpoint_addr(&self) -> Option<String> {
        let bound_addr = self.bound_addr.as_deref()?;
        match self.endpoint_path.as_deref() {
            None | Some("/") => Some(bound_addr.to_string()),
            Some(endpoint_path) => Some(format!("{bound_addr}{endpoint_path}")),
        }
    }

    /// Send a server notification to connected clients.
    ///
    /// Notifications are gated against each connection's negotiated
    /// capabilities by its connection loop.
    pub fn send_server_notification(&self, notification: &ServerNotification) {
        if let Some(fanout) = &self.fanout {
            fanout(notification);
            return;
        }
        if let Err(e) = self.notification_tx.try_send(notification.clone()) {
            error!(
                "Failed to send server notification {:?}: {}",
                notification, e
            );
        }
    }
}

/// Handle for controlling a running TCP MCP server
///
/// Unlike [`ServerHandle`] which manages a single connection, `TcpServerHandle`
/// manages an accept loop that spawns handlers for multiple connections.
pub struct TcpServerHandle {
    /// Join handle for the accept loop task.
    handle: JoinHandle<()>,
    /// Token used to signal shutdown to the accept loop.
    shutdown_token: CancellationToken,
    /// The bound listener address.
    ///
    /// Always present: TCP servers are always bound to a socket address.
    pub bound_addr: SocketAddr,
}

/// Handle for controlling a running Unix domain socket MCP server
///
/// Like [`TcpServerHandle`], it manages an accept loop that spawns handlers
/// for multiple connections.
#[cfg(unix)]
pub struct UnixServerHandle {
    /// Join handle for the accept loop task.
    handle: JoinHandle<()>,
    /// Token used to signal shutdown to the accept loop.
    shutdown_token: CancellationToken,
    /// The path of the bound socket file.
    pub path: PathBuf,
}

#[cfg(unix)]
impl UnixServerHandle {
    /// Stop accepting new connections, wait for the accept loop to finish, and
    /// remove the socket file.
    ///
    /// Existing connections continue until they complete or their clients
    /// disconnect.
    pub async fn stop(self) -> Result<()> {
        self.shutdown_token.cancel();
        self.handle
            .await
            .map_err(|e| Error::InternalError(format!("Unix socket accept loop failed: {e}")))?;
        remove_socket_file(&self.path)?;
        Ok(())
    }
}

impl TcpServerHandle {
    /// Stop accepting new connections and wait for the accept loop to finish.
    ///
    /// Note: This stops accepting new connections but does not terminate
    /// existing connections - they will continue until they complete or
    /// their clients disconnect.
    pub async fn stop(self) -> Result<()> {
        // Signal shutdown
        self.shutdown_token.cancel();

        // Wait for the accept loop to complete
        self.handle
            .await
            .map_err(|e| Error::InternalError(format!("TCP accept loop failed: {e}")))?;
        Ok(())
    }
}

/// Build the notification that cancels an abandoned request of the server.
fn cancellation_notice(request_id: RequestId) -> JSONRPCMessage {
    let notification = ServerNotification::cancelled(
        Some(request_id),
        Some("the server stopped waiting for the response".to_owned()),
    );
    JSONRPCMessage::Notification(create_jsonrpc_notification(&notification))
}

/// Build the error response for a repeated initialize request.
fn reinitialize_error_response(id: RequestId) -> JSONRPCMessage {
    JSONRPCMessage::Response(JSONRPCResponse::Error(JSONRPCErrorResponse {
        jsonrpc: JSONRPC_VERSION.to_string(),
        id: Some(id),
        error: ErrorObject {
            code: INVALID_REQUEST,
            message: "initialize may only be sent once per connection".to_string(),
            data: None,
        },
    }))
}

/// Build the JSON-RPC parse error response for a malformed message.
fn parse_error_response() -> JSONRPCMessage {
    JSONRPCMessage::Response(JSONRPCResponse::Error(JSONRPCErrorResponse {
        jsonrpc: JSONRPC_VERSION.to_string(),
        id: None,
        error: ErrorObject {
            code: PARSE_ERROR,
            message: "Parse error".to_string(),
            data: None,
        },
    }))
}

/// Check whether a notification may go to the client.
///
/// A legacy connection gates each notification by the capabilities that the
/// server advertised, and log messages by the `logging/setLevel` level. A
/// connection without the handshake carries only the notifications of a
/// request: change notifications reach a modern client through
/// `subscriptions/listen`.
fn notification_permitted(
    legacy: Option<&LegacySession>,
    notification: &ServerNotification,
) -> bool {
    let Some(session) = legacy else {
        return matches!(
            notification,
            ServerNotification::Progress { .. }
                | ServerNotification::Cancelled { .. }
                | ServerNotification::LoggingMessage { .. }
                | ServerNotification::SubscriptionsAcknowledged { .. }
        );
    };
    let caps = &session.server_capabilities;
    match notification {
        ServerNotification::LoggingMessage { level, .. } => {
            caps.logging.is_some() && session.admits_log(*level)
        }
        ServerNotification::ResourceUpdated { .. } => caps
            .resources
            .as_ref()
            .and_then(|c| c.subscribe)
            .unwrap_or(false),
        ServerNotification::ResourceListChanged { .. } => caps
            .resources
            .as_ref()
            .and_then(|c| c.list_changed)
            .unwrap_or(false),
        ServerNotification::ToolListChanged { .. } => caps
            .tools
            .as_ref()
            .and_then(|c| c.list_changed)
            .unwrap_or(false),
        ServerNotification::PromptListChanged { .. } => caps
            .prompts
            .as_ref()
            .and_then(|c| c.list_changed)
            .unwrap_or(false),
        ServerNotification::ElicitationComplete { .. } => true,
        // The Tasks extension is modern only.
        ServerNotification::TaskStatus { .. } => false,
        ServerNotification::SubscriptionsAcknowledged { .. } => false,
        ServerNotification::Progress { .. } | ServerNotification::Cancelled { .. } => true,
    }
}

/// Return the wire message of a notification that may go to the client, or
/// `None` for one that the connection does not send.
fn gated_notification(
    legacy: Option<&LegacySession>,
    notification: &ServerNotification,
) -> Option<JSONRPCMessage> {
    if notification_permitted(legacy, notification) {
        Some(JSONRPCMessage::Notification(create_jsonrpc_notification(
            notification,
        )))
    } else {
        debug!("Skipping notification {:?}: not permitted", notification);
        None
    }
}

/// Return the wire messages of one notification: the copies for the open
/// subscriptions, and, unless it is an acknowledgment, the notification
/// itself when the connection sends it.
fn route_notification(
    legacy: Option<&LegacySession>,
    hub: &SubscriptionHub,
    notification: &ServerNotification,
) -> Vec<JSONRPCMessage> {
    let mut messages: Vec<_> = hub
        .route(notification)
        .iter()
        .map(subscriptions::notification_message)
        .collect();
    if !matches!(
        notification,
        ServerNotification::SubscriptionsAcknowledged { .. }
    ) && let Some(message) = gated_notification(legacy, notification)
    {
        messages.push(message);
    }
    messages
}

/// The authenticated principal of a request.
///
/// A transport that authenticates its requests puts it into their
/// extensions. The request state of a held handler then binds to it, so that
/// only the same principal can resume the handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPrincipal(pub String);

/// The decoded `Mcp-Param-*` headers of a modern HTTP request, keyed by the
/// lowercase name portion.
///
/// A transport that mirrors tool parameters into headers puts them into the
/// extensions of each `tools/call`, and the endpoint checks them against the
/// tool's `x-mcp-header` annotations. A hook for the HTTP transport of
/// `tmcp-http`. Not a stable API.
#[doc(hidden)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamHeaders(pub HashMap<String, String>);

/// The most `tools/list` pages that the endpoint reads to find a tool.
const MAX_TOOL_PAGES: usize = 64;

/// The endpoint of a server that serves modern requests that each arrive on
/// their own, such as the POST requests of the HTTP transport.
///
/// One handler instance serves every request of the endpoint, and its held
/// handlers and subscriptions span the requests. A hook for the HTTP
/// transport of `tmcp-http`. Not a stable API.
#[doc(hidden)]
pub struct ModernEndpoint {
    /// The handler that serves every request.
    handler: Arc<dyn ServerHandler>,
    /// The dispatch state that the requests share.
    dispatch: Arc<Dispatch>,
}

impl ModernEndpoint {
    /// Create an endpoint with one handler of `server`.
    pub fn new(server: &Server) -> Self {
        Self {
            handler: Arc::from((server.connection_factory)()),
            dispatch: Arc::new(Dispatch::new(server)),
        }
    }

    /// Return the protocol versions of the endpoint.
    pub fn versions(&self) -> &SupportedProtocolVersions {
        &self.dispatch.versions
    }

    /// Route a request: `None` for a request without a modern protocol
    /// version, and else its request context or the error that answers it.
    pub fn route(&self, request: &JSONRPCRequest) -> Option<Result<RequestContext>> {
        // A legacy server serves no modern request.
        if request_era(request) != Era::Modern || !self.dispatch.versions.supports_era(Era::Modern)
        {
            return None;
        }
        Some(
            era::route(request, None, &self.dispatch.versions).map(|routed| match routed {
                Routed::Request(context) => *context,
                Routed::Initialize => unreachable!("initialize carries no modern protocol version"),
            }),
        )
    }

    /// Serve one modern request with the protocol context `request_context`.
    ///
    /// The notifications of the request go to `notifications`. `cancel`
    /// cancels the request, as a client that closes its response stream does.
    pub async fn serve(
        &self,
        request: JSONRPCRequest,
        request_context: RequestContext,
        extensions: http::Extensions,
        cancel: CancellationToken,
        notifications: mpsc::Sender<ServerNotification>,
    ) -> JSONRPCResponse {
        // A context of this endpoint outlives its POST when a handler keeps
        // it, as a task does: server-wide notifications go to the hub.
        let dispatch = Arc::clone(&self.dispatch);
        let context = ServerCtx::notification_only(notifications)
            .with_broadcast(Arc::new(move |notification| {
                dispatch.route(notification);
            }))
            .with_extensions(extensions)
            .for_request(request.id.clone(), cancel)
            .with_request_context(request_context);
        if let Err(error) = self.check_param_headers(&request, &context).await {
            return error_response(Era::Modern, request.id, error);
        }
        dispatch_request(&self.handler, request, &context, &self.dispatch).await
    }

    /// Check the `Mcp-Param-*` headers of a `tools/call` against the
    /// annotations of its tool: each annotated argument needs a header that
    /// matches it, and each header of an annotation needs its argument.
    async fn check_param_headers(
        &self,
        request: &JSONRPCRequest,
        context: &ServerCtx,
    ) -> Result<()> {
        let Some(headers) = context.extensions().get::<ParamHeaders>() else {
            return Ok(());
        };
        if request.request.method != "tools/call" {
            return Ok(());
        }
        let params = request.request.params.as_ref();
        let Some(name) = params
            .and_then(|params| params.other.get("name"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let arguments = params.and_then(|params| params.other.get("arguments"));
        // The handler can change its tools without a notification, so only
        // its current list can refuse a call.
        let cached = self
            .dispatch
            .header_params
            .lock()
            .expect("the header parameter cache is not poisoned")
            .get(name)
            .cloned();
        if let Some(params) = cached
            && check_headers(&params, headers, arguments).is_ok()
        {
            return Ok(());
        }
        match self.list_header_params(name, context).await? {
            Some(params) => check_headers(&params, headers, arguments),
            None => Ok(()),
        }
    }

    /// Return the header parameters of the tool `name` from the handler's
    /// tool list, and cache them. A tool that the list lacks has none to
    /// check, and its call fails on its own. A tool with invalid annotations
    /// is the handler's error, and has none to check either.
    async fn list_header_params(
        &self,
        name: &str,
        context: &ServerCtx,
    ) -> Result<Option<Arc<[HeaderParam]>>> {
        let mut cursor = None;
        for _ in 0..MAX_TOOL_PAGES {
            let page = self.handler.list_tools(context, cursor).await?;
            if let Some(tool) = page.tools.iter().find(|tool| tool.name == name) {
                let params: Arc<[HeaderParam]> = match tool.header_params() {
                    Ok(params) => params.into(),
                    Err(error) => {
                        warn!("{error}");
                        Arc::from([])
                    }
                };
                self.dispatch
                    .header_params
                    .lock()
                    .expect("the header parameter cache is not poisoned")
                    .insert(name.to_owned(), Arc::clone(&params));
                return Ok(Some(params));
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(None)
    }

    /// Route a notification to the open subscriptions, and return the copies
    /// for the stream that carries it: an acknowledgment opens its
    /// subscription and goes to its own stream.
    pub fn route_notification(&self, notification: &ServerNotification) -> Vec<ServerNotification> {
        self.dispatch.route(notification)
    }
}

/// Check the parameter headers of a call against the header parameters of its
/// tool.
fn check_headers(
    params: &[HeaderParam],
    headers: &ParamHeaders,
    arguments: Option<&Value>,
) -> Result<()> {
    for param in params {
        let header = headers.0.get(&param.name.to_ascii_lowercase());
        if !param.matches(header.map(String::as_str), arguments) {
            let body = param.value_in(arguments);
            return Err(Error::HeaderMismatch(format!(
                "{} header value {} does not match body value {}",
                param.header_name(),
                header.map_or("(none)".to_owned(), |value| format!("'{value}'")),
                body.map_or("(none)".to_owned(), |value| format!("'{value}'")),
            )));
        }
    }
    Ok(())
}

/// Return the JSON-RPC response that answers a request with `error`, with the
/// error codes of `era`. A hook for the HTTP transport of `tmcp-http`. Not a
/// stable API.
#[doc(hidden)]
pub fn error_response(era: Era, id: RequestId, error: Error) -> JSONRPCResponse {
    jsonrpc_response_in::<()>(era, id, Err(error))
}

/// The request dispatch state that the requests of a connection share.
struct Dispatch {
    /// The protocol versions of the server.
    versions: SupportedProtocolVersions,
    /// The cache hints of a cacheable result that sets none.
    cache: CacheHints,
    /// The server software from `describe`, for the `_meta` of modern
    /// results. The first modern request fills it.
    server_info: OnceCell<Option<Implementation>>,
    /// The handlers that wait for the retry of a request that asked for
    /// client input.
    held: HeldTable,
    /// The open subscriptions of modern clients.
    hub: SubscriptionHub,
    /// The header parameters of each tool that a modern HTTP call has looked
    /// up. A change of the tool list clears it.
    header_params: StdMutex<HashMap<String, Arc<[HeaderParam]>>>,
}

impl Dispatch {
    /// Create the dispatch state of `server`.
    fn new(server: &Server) -> Self {
        Self {
            versions: server.protocol_versions.clone(),
            cache: server.cache,
            server_info: OnceCell::new(),
            held: HeldTable::new(),
            hub: SubscriptionHub::default(),
            header_params: StdMutex::new(HashMap::new()),
        }
    }

    /// Route a server-wide notification to the open subscriptions, and
    /// return the copies for the stream that carries it.
    fn route(&self, notification: &ServerNotification) -> Vec<ServerNotification> {
        if matches!(notification, ServerNotification::ToolListChanged { .. }) {
            self.header_params
                .lock()
                .expect("the header parameter cache is not poisoned")
                .clear();
        }
        self.hub.route(notification)
    }

    /// Return the server software for modern results, from `describe` on
    /// the first call.
    async fn server_info(
        &self,
        connection: &dyn ServerHandler,
        context: &ServerCtx,
    ) -> Option<&Implementation> {
        self.server_info
            .get_or_init(|| async {
                connection
                    .describe(context)
                    .await
                    .ok()
                    .and_then(|description| description.server_info)
            })
            .await
            .as_ref()
    }
}

/// Return the era of a request for an error that answers it before routing:
/// modern when its `_meta` names a protocol version.
fn request_era(request: &JSONRPCRequest) -> Era {
    let modern = request
        .request
        .params
        .as_ref()
        .and_then(|params| params._meta.as_ref())
        .and_then(|meta| meta.protocol_version.as_ref())
        .is_some();
    if modern { Era::Modern } else { Era::Legacy }
}

/// Record the level of a legacy `logging/setLevel` request, so that the
/// connection filters its log messages.
fn record_legacy_level(session: &LegacySession, request: &JSONRPCRequest) {
    if request.request.method != "logging/setLevel" {
        return;
    }
    let level = request
        .request
        .params
        .as_ref()
        .and_then(|params| params.other.get("level"))
        .and_then(|level| serde_json::from_value::<LoggingLevel>(level.clone()).ok());
    if let Some(level) = level {
        session.set_log_level(level);
    }
}

/// Spawn a task to handle a request and queue its outcome.
///
/// Every request queues exactly one item: its response, or None when the
/// response is suppressed by cancellation. The None still wakes the
/// connection loop so post-disconnect draining always terminates.
fn spawn_request_handler(
    connection: &Arc<dyn ServerHandler>,
    request: JSONRPCRequest,
    outbound_tx: mpsc::Sender<Option<JSONRPCMessage>>,
    context: &ServerCtx,
    dispatch: &Arc<Dispatch>,
) {
    let conn = connection.clone();
    let dispatch = dispatch.clone();

    // Track the request as in flight before yielding to the loop, so a
    // cancellation notification processed next is not ignored.
    let ctx = context.begin_request(&request.id);

    tokio::spawn(async move {
        let request_id = request.id.clone();
        let response = dispatch_request(&conn, request, &ctx, &dispatch).await;
        let suppressed = ctx.finish_request();

        let payload = if suppressed {
            tracing::info!("Server suppressing response for cancelled request: {request_id:?}");
            None
        } else {
            let message = JSONRPCMessage::Response(response);
            tracing::info!("Server sending {}", message.summary());
            Some(message)
        };
        if outbound_tx.send(payload).await.is_err() {
            error!("Failed to queue response for request {request_id:?}");
        }
    });
}

/// Answer a legacy initialize request, and return its response and, on
/// success, the state of the legacy connection.
///
/// The handshake negotiates a legacy version, builds the result from
/// [`ServerHandler::describe`], and calls
/// [`ServerHandler::on_legacy_initialize`].
async fn legacy_initialize(
    connection: &dyn ServerHandler,
    request: JSONRPCRequest,
    context: &ServerCtx,
    versions: &SupportedProtocolVersions,
) -> (JSONRPCMessage, Option<LegacySession>) {
    let JSONRPCRequest {
        id,
        request: Request { params, .. },
        ..
    } = request;
    let session = match parse_typed_request::<ClientRequest>("initialize", params) {
        Ok(ClientRequest::Initialize {
            protocol_version,
            capabilities,
            client_info,
            ..
        }) => {
            initialize_session(
                connection,
                &id,
                &protocol_version,
                *capabilities,
                client_info,
                context,
                versions,
            )
            .await
        }
        Ok(_) => unreachable!("initialize method deserialized as another request"),
        Err(error) => Err(error),
    };
    match session {
        Ok((result, session)) => (
            JSONRPCMessage::Response(jsonrpc_response_in(Era::Legacy, id, Ok(result))),
            Some(session),
        ),
        Err(error) => (
            JSONRPCMessage::Response(jsonrpc_response_in::<()>(Era::Legacy, id, Err(error))),
            None,
        ),
    }
}

/// Run the legacy handshake of one initialize request.
async fn initialize_session<H: ServerHandler + ?Sized>(
    connection: &H,
    id: &RequestId,
    requested: &ProtocolVersion,
    capabilities: ClientCapabilities,
    client_info: Implementation,
    context: &ServerCtx,
    versions: &SupportedProtocolVersions,
) -> Result<(InitializeResult, LegacySession)> {
    let negotiated = era::negotiate_legacy(requested, versions)?;
    let request_context = RequestContext {
        protocol_version: negotiated.clone(),
        client_capabilities: capabilities.clone(),
        client_info: Some(client_info.clone()),
        log_level: None,
    };
    let ctx = context
        .with_request_id(id.clone())
        .with_request_context(request_context);
    let description = connection.describe(&ctx).await?;
    connection.on_legacy_initialize(&ctx).await?;
    let result = description.to_initialize_result(negotiated.clone());
    let session = LegacySession {
        protocol_version: negotiated,
        client_capabilities: capabilities,
        client_info,
        server_capabilities: description.capabilities,
        log_level: StdMutex::new(None),
    };
    Ok((result, session))
}

/// Answer a `server/discover` request from [`ServerHandler::describe`].
async fn discover<H: ServerHandler + ?Sized>(
    connection: &H,
    context: &ServerCtx,
    versions: &SupportedProtocolVersions,
) -> Result<Value> {
    let description = connection.describe(context).await?;
    let modern = versions
        .of_era(Era::Modern)
        .map(|versions| versions.as_slice().to_vec())
        .unwrap_or_default();
    let mut result = serde_json::to_value(description.to_discover_result(modern))?;
    if let Some(server_info) = &description.server_info
        && let Some(object) = result.as_object_mut()
    {
        object.insert(
            "_meta".to_owned(),
            serde_json::json!({ META_SERVER_INFO: server_info }),
        );
    }
    Ok(result)
}

/// Turn the outcome of a handler into the wire result of `method` in `era`.
///
/// An input-required error becomes the result of a modern request that
/// accepts one. The result takes the wire form of its era.
fn finish_result(
    era: Era,
    method: &str,
    result: Result<Value>,
    server_info: Option<&Implementation>,
    cache: CacheHints,
) -> Result<Value> {
    let mut value = match result {
        Err(Error::InputRequired(input)) => {
            if era == Era::Modern && era::accepts_input_required(method) {
                serde_json::to_value(*input)?
            } else {
                return Err(Error::InternalError(format!(
                    "{method} cannot ask for client input in a {era:?} request"
                )));
            }
        }
        other => other?,
    };
    match era {
        Era::Modern => project_modern_result(method, &mut value, server_info, cache),
        Era::Legacy => project_legacy_result(method, &mut value),
    }
    Ok(value)
}

/// Parse one request, dispatch it to the handler with the request context
/// `context`, and build its response in the era of the request.
async fn dispatch_request(
    connection: &Arc<dyn ServerHandler>,
    request: JSONRPCRequest,
    context: &ServerCtx,
    dispatch: &Dispatch,
) -> JSONRPCResponse {
    let JSONRPCRequest {
        id,
        request: Request { method, params },
        ..
    } = request;
    tracing::info!("Server handling request: {:?} method: {}", id, method);
    let era = context.era();

    // The digest of the params binds the request state of a held handler to
    // its request; params whose `_meta` does not encode have none.
    let params_map = params.clone().and_then(|params| params_object(params).ok());
    let result = match parse_typed_request::<ClientRequest>(&method, params) {
        Ok(ClientRequest::Discover { .. }) => {
            discover(connection.as_ref(), context, &dispatch.versions).await
        }
        Ok(ClientRequest::SubscriptionsListen { notifications, .. }) => {
            listen(connection.as_ref(), context, &dispatch.hub, &notifications).await
        }
        Ok(client_request) if era::accepts_input_required(&method) => match era {
            Era::Modern => {
                let principal = context
                    .extensions()
                    .get::<RequestPrincipal>()
                    .map(|principal| principal.0.as_str());
                let binding = StateBinding::new(&method, params_map.as_ref(), principal);
                held_round(
                    connection,
                    client_request,
                    context,
                    &dispatch.held,
                    &binding,
                )
                .await
            }
            Era::Legacy => legacy_rounds(connection.as_ref(), client_request, context).await,
        },
        Ok(
            client_request @ (ClientRequest::GetTask { .. }
            | ClientRequest::UpdateTask { .. }
            | ClientRequest::CancelTask { .. }),
        ) => match require_tasks_extension(context) {
            Ok(()) => connection.handle_request(context, client_request).await,
            Err(error) => Err(error),
        },
        Ok(client_request) => connection.handle_request(context, client_request).await,
        Err(Error::MethodNotFound(_)) if !custom::is_client_request_method(&method) => {
            custom_request(connection.as_ref(), context, &method, params_map).await
        }
        Err(e) => Err(e),
    };
    let server_info = match era {
        Era::Modern => dispatch.server_info(connection.as_ref(), context).await,
        Era::Legacy => None,
    };
    let result = result.and_then(|value| refuse_unwanted_task(context, value));
    let result = finish_result(era, &method, result, server_info, dispatch.cache);
    jsonrpc_response_in(era, id, result)
}

/// Check that the client of the current request declared the Tasks
/// extension.
fn require_tasks_extension(context: &ServerCtx) -> Result<()> {
    if context.client_supports_extension(TASKS_EXTENSION) {
        Ok(())
    } else {
        Err(missing_tasks_extension())
    }
}

/// Refuse a task handle for a request that cannot receive one: a legacy
/// request, or a modern one whose client did not declare the Tasks
/// extension. A server must never send a task to such a client.
fn refuse_unwanted_task(context: &ServerCtx, result: Value) -> Result<Value> {
    if ResultType::of(&result) == ResultType::Task && !context.accepts_tasks() {
        return Err(missing_tasks_extension());
    }
    Ok(result)
}

/// Serve one `subscriptions/listen` request.
///
/// The subscription takes the types of the filter that the server supports,
/// sends its acknowledgment first, and stays open until the client cancels it
/// or the connection closes. A closed connection ends it with an empty result
/// that names the subscription.
async fn listen<H: ServerHandler + ?Sized>(
    connection: &H,
    context: &ServerCtx,
    hub: &SubscriptionHub,
    requested: &SubscriptionFilter,
) -> Result<Value> {
    let id = context
        .request_id()
        .cloned()
        .expect("a dispatched request has an ID");
    if requested
        .task_ids
        .as_ref()
        .is_some_and(|ids| !ids.is_empty())
    {
        require_tasks_extension(context)?;
    }
    let description = connection.describe(context).await?;
    let accepted = subscriptions::accept(requested, &description.capabilities);
    let follows_resources = accepted.resource_subscriptions.is_some();
    let sink = context
        .extensions()
        .get::<SubscriptionSink>()
        .map(|sink| sink.0.clone());
    hub.open(id.clone(), accepted.clone(), sink);
    if follows_resources {
        connection
            .resource_subscriptions_changed(context, &hub.resource_uris())
            .await?;
    }
    context.notify(ServerNotification::SubscriptionsAcknowledged {
        notifications: accepted,
        _meta: Some(subscription_meta(&id)),
    })?;
    let cancelled = tokio::select! {
        () = context.cancelled() => true,
        () = context.connection_closed() => false,
    };
    hub.close(&id);
    if follows_resources {
        connection
            .resource_subscriptions_changed(context, &hub.resource_uris())
            .await?;
    }
    if cancelled {
        return Err(Error::Cancelled {
            request_id: id.to_string(),
        });
    }
    Ok(serde_json::json!({ "_meta": subscription_meta(&id) }))
}

/// Answer a request with a method outside the MCP schema with
/// [`ServerHandler::custom_request`], within the payload limit of the handler.
async fn custom_request<H: ServerHandler + ?Sized>(
    connection: &H,
    context: &ServerCtx,
    method: &str,
    params: Option<serde_json::Map<String, serde_json::Value>>,
) -> Result<Value> {
    if let Some(params) = &params {
        custom::check_payload(method, params, connection.custom_request_limit())?;
    }
    connection
        .custom_request(context, method, params.map(serde_json::Value::Object))
        .await
}

/// Handle one custom request with a server handler, without a transport.
///
/// The request takes the path of a custom request on a connection: tmcp
/// checks the payload limit of the handler and calls
/// [`ServerHandler::custom_request`]. `context` is the context of this
/// request, as for [`handle_request`]; a context with a modern request
/// context serves a modern request.
///
/// # Errors
///
/// Returns [`Error::InvalidRequest`] when `context` has no request ID, and the
/// error of the handler, or [`Error::Cancelled`] when the token of `context`
/// is cancelled.
pub async fn handle_custom_request<H>(
    handler: &H,
    context: &ServerCtx,
    method: &str,
    params: Option<serde_json::Map<String, serde_json::Value>>,
) -> Result<Value>
where
    H: ServerHandler + ?Sized,
{
    let Some(request_id) = context.request_id().cloned() else {
        return Err(Error::InvalidRequest(
            "a request context needs a request ID: use ServerCtx::for_request".to_owned(),
        ));
    };
    let result = custom_request(handler, context, method, params).await;
    if context.is_cancelled() {
        return Err(Error::Cancelled {
            request_id: request_id.to_string(),
        });
    }
    result
}

/// The most rounds of client input that a legacy request runs for a handler
/// that asks with explicit input-required results.
const MAX_LEGACY_INPUT_ROUNDS: usize = 8;

/// Return the request that a held handler answers: the request of
/// `context`, with the progress token and log level of `request`.
fn current_request(context: &ServerCtx, request: &ClientRequest) -> Current {
    Current {
        cancel: context.cancel_token().unwrap_or_default(),
        progress_token: request.meta().and_then(|meta| meta.progress_token.clone()),
        progress_counter: Arc::default(),
        log_level: context
            .request_context()
            .and_then(|request| request.log_level),
    }
}

/// Run one round of a modern request that may ask for client input.
///
/// A retry whose request state names a held handler resumes it. Any other
/// request starts its handler on a task of its own. The round ends with the
/// outcome of the handler, or with an input-required result when the handler
/// asks for input, which keeps the handler until the retry.
async fn held_round(
    connection: &Arc<dyn ServerHandler>,
    request: ClientRequest,
    context: &ServerCtx,
    table: &HeldTable,
    binding: &StateBinding,
) -> Result<Value> {
    let current = current_request(context, &request);
    let (responses, state) = request.input();
    let (responses, state) = (responses.cloned(), state.map(str::to_owned));
    let held = match state
        .as_deref()
        .and_then(|state| table.resume(state, binding, responses.as_ref(), current.clone()))
    {
        Some(resumed) => resumed?,
        None => {
            let held = table.start(current);
            let handler_context = context
                .with_held(Arc::clone(&held))
                .with_input(responses, state);
            let connection = Arc::clone(connection);
            let task_held = Arc::clone(&held);
            tokio::spawn(async move {
                let outcome = connection.handle_request(&handler_context, request).await;
                task_held.finish(outcome);
            });
            held
        }
    };
    match held.next_event().await {
        Event::Outcome(outcome) => {
            table.forget(&held);
            outcome
        }
        Event::Asks(requests) => {
            let state = table.park(&held, binding)?;
            Ok(serde_json::to_value(InputRequiredResult::new(
                Some(requests),
                Some(state),
            ))?)
        }
    }
}

/// Run a legacy request whose handler may ask for input with explicit
/// input-required results.
///
/// The legacy era lets the server ask the client directly, so each round
/// sends the input requests as legacy requests at the same time, and runs the
/// handler again with the answers and the request state.
async fn legacy_rounds(
    connection: &dyn ServerHandler,
    request: ClientRequest,
    context: &ServerCtx,
) -> Result<Value> {
    let mut round_context = context.clone();
    for _ in 0..MAX_LEGACY_INPUT_ROUNDS {
        match connection
            .handle_request(&round_context, request.clone())
            .await
        {
            Err(Error::InputRequired(input)) => {
                let asks = input
                    .input_requests
                    .iter()
                    .flat_map(InputRequests::iter)
                    .map(|(key, ask)| async move {
                        let answer = match ask {
                            InputRequest::Elicit(params) => {
                                serde_json::to_value(context.elicit((**params).clone()).await?)
                            }
                            InputRequest::CreateMessage(params) => serde_json::to_value(
                                context.create_message((**params).clone()).await?,
                            ),
                            InputRequest::ListRoots(_) => {
                                serde_json::to_value(context.list_roots().await?)
                            }
                        }?;
                        Ok::<_, Error>((key.clone(), answer))
                    });
                let answers = try_join_all(asks).await?;
                let responses = InputResponses(answers.into_iter().collect());
                round_context = context.with_input(Some(responses), input.request_state.clone());
            }
            outcome => return outcome,
        }
    }
    Err(Error::InternalError(format!(
        "the handler asked for client input more than {MAX_LEGACY_INPUT_ROUNDS} times"
    )))
}

/// Handle one client request with a server handler, without a transport.
///
/// The request takes the path of a request on a connection: tmcp calls
/// [`ServerHandler::handle_request`], so an override of it (middleware) and
/// the conversion of invalid tool parameters into a tool error apply. The
/// result and the error are those that a [`Client`](crate::Client) across a
/// transport returns, and the result decodes into `T`.
///
/// `context` is the context of this request: derive it with
/// [`ServerCtx::for_request`] from a connection context, such as
/// [`ServerCtx::in_process`]. A request whose `_meta` names a modern protocol
/// version is served as a modern request; a context with a request context
/// (see [`ServerCtx::with_request_context`]) serves its era; any other request
/// is legacy. An initialize request negotiates a legacy version as a
/// connection does, and `server/discover` answers from
/// [`ServerHandler::describe`]. The host calls [`ServerHandler::on_connect`],
/// [`ServerHandler::notification`], and [`ServerHandler::on_shutdown`] itself.
///
/// The handler runs in the task of the caller. When the token of `context` is
/// cancelled, the handler sees the cancellation, and this function returns
/// [`Error::Cancelled`] after the handler finishes, because a connection
/// sends no response for a cancelled request.
///
/// # Errors
///
/// Returns [`Error::InvalidRequest`] when `context` has no request ID.
pub async fn handle_request<H, T>(
    handler: &H,
    context: &ServerCtx,
    request: ClientRequest,
) -> Result<T>
where
    H: ServerHandler + ?Sized,
    T: DeserializeOwned,
{
    let Some(request_id) = context.request_id().cloned() else {
        return Err(Error::InvalidRequest(
            "a request context needs a request ID: use ServerCtx::for_request".to_owned(),
        ));
    };
    let method = request.method();
    let context = match request.meta().and_then(RequestContext::from_meta) {
        Some(request_context) => context.with_request_context(request_context?),
        None => context.clone(),
    };
    let era = context.era();
    let result = match request {
        ClientRequest::Initialize {
            protocol_version,
            capabilities,
            client_info,
            ..
        } => initialize_session(
            handler,
            &request_id,
            &protocol_version,
            *capabilities,
            client_info,
            &context,
            &SupportedProtocolVersions::default(),
        )
        .await
        .and_then(|(result, _)| serde_json::to_value(result).map_err(Into::into)),
        ClientRequest::Discover { .. } => {
            discover(handler, &context, &SupportedProtocolVersions::modern_only()).await
        }
        request => handler.handle_request(&context, request).await,
    };
    let result = finish_result(era, method, result, None, CacheHints::default());
    if context.is_cancelled() {
        return Err(Error::Cancelled {
            request_id: request_id.to_string(),
        });
    }
    RequestHandler::decode_response(method, jsonrpc_response_in(era, request_id, result))
}

/// Handle a notification using the Connection trait
async fn handle_notification(
    connection: &dyn ServerHandler,
    notification: JSONRPCNotification,
    context: &ServerCtx,
) -> Result<()> {
    debug!(
        "Received notification: {}",
        notification.notification.method
    );

    match parse_typed_notification::<ClientNotification>(notification.notification) {
        Ok(typed) => {
            if let ClientNotification::Cancelled {
                request_id,
                reason: _,
                _meta: _,
            } = &typed
                && let Some(request_id) = request_id.clone()
            {
                context.mark_cancelled(&request_id);
            }
            connection.notification(context, typed).await
        }
        Err(e) => {
            warn!("Failed to deserialize client notification: {}", e);
            Ok(())
        }
    }
}
