//! The server: its configuration, its transports, and the handle of a running
//! server.

/// One connection to one client.
pub mod connection;
/// The dispatch of one request to a handler.
pub mod dispatch;
/// The endpoint of modern requests that each arrive on their own.
pub mod endpoint;
/// Handlers that wait for client input.
pub mod held;
/// Listeners that serve many connections.
pub mod listener;
/// Explicit input-required results that tmcp answers itself.
mod rounds;
/// What one request may still send.
pub mod scope;
/// Integrity-protected request state.
mod state;
/// Subscriptions to change notifications.
pub mod subscriptions;

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::{net::SocketAddr, sync::Arc};

use connection::Connection;
use listener::ListenerHandle;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::ToSocketAddrs,
    runtime::Builder,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Error, Result, ServerHandler,
    schema::{CacheHints, ServerNotification, SupportedProtocolVersions},
    transport::{GenericDuplex, StdioTransport, StreamTransport, Transport},
};

/// Fan-out delivering a server notification to every active session.
pub type NotificationFanout = Box<dyn Fn(&ServerNotification) + Send + Sync>;

/// Creates the handler of a connection or an endpoint.
type HandlerFactory = Arc<dyn Fn() -> Arc<dyn ServerHandler> + Send + Sync>;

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
    /// The cache hints of a list or discovery result that sets none.
    cache: CacheHints,
    /// The key that signs the request state; `None` for a random one.
    state_key: Option<[u8; 32]>,
}

impl Server {
    /// Create a new server with a handler factory.
    ///
    /// The factory makes one handler for each stdio, stream, TCP, or Unix
    /// connection and for each legacy HTTP session. All modern HTTP requests
    /// share one handler.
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
    ///             .with_tools()
    ///             .with_prompts_list_changed()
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
            connection_factory: Arc::new(move || Arc::new(factory()) as Arc<dyn ServerHandler>),
            protocol_versions: SupportedProtocolVersions::default(),
            cache: CacheHints::default(),
            state_key: None,
        }
    }

    /// Replace the MCP protocol versions accepted by this server.
    pub fn with_protocol_versions(mut self, versions: SupportedProtocolVersions) -> Self {
        self.protocol_versions = versions;
        self
    }

    /// Return the protocol versions that the server accepts.
    pub fn protocol_versions(&self) -> &SupportedProtocolVersions {
        &self.protocol_versions
    }

    /// Set the cache hints of `server/discover` and of the lists, when their
    /// results set none.
    ///
    /// The default is `ttlMs: 0` and `cacheScope: "private"`, which is always
    /// safe. A result sets its own hints with its `with_cache` builder. Give a
    /// list the same scope on every page. The contents of a resource can be
    /// private to a user, so a `resources/read` result keeps the default
    /// unless it sets its own hints. A legacy result carries no hints.
    pub fn with_cache_hints(mut self, hints: CacheHints) -> Self {
        self.cache = hints;
        self
    }

    /// Sign the state of explicit input-required results with `key`, so that
    /// the instances of a server that share the key accept each other's state.
    ///
    /// Without a key, each connection, and the HTTP endpoint, makes a random
    /// one. The key protects the state from changes, but does not hide it from
    /// the client. A handler that waits in
    /// [`ServerCtx::elicit`](crate::ServerCtx::elicit) or another ask lives in
    /// one process, so its retry must reach the same instance.
    pub fn with_state_key(mut self, key: [u8; 32]) -> Self {
        self.state_key = Some(key);
        self
    }

    /// Create the handler of a connection or an endpoint.
    fn create_handler(&self) -> Arc<dyn ServerHandler> {
        (self.connection_factory)()
    }

    /// Serve a single connection using the provided transport
    /// This is a convenience method that starts the server and waits for
    /// completion
    pub(crate) async fn serve(self, transport: Box<dyn Transport>) -> Result<()> {
        ServerHandle::from_transport(self, transport)
            .await?
            .join()
            .await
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
    /// Each connection gets a handler of its own. The returned
    /// [`ListenerHandle`] stops the loop. The open connections continue until
    /// they complete or their clients disconnect.
    pub async fn serve_tcp(self, addr: impl ToSocketAddrs) -> Result<ListenerHandle<SocketAddr>> {
        listener::serve_tcp(self, addr).await
    }

    /// Serve Unix domain socket connections at `path` by accepting them in a
    /// loop.
    ///
    /// The server binds a new socket file at `path`, which must not exist, and
    /// gives it mode 0600, so that only its owner can connect. A socket in a
    /// directory that only the owner can enter closes the window between the
    /// bind and the mode change. The returned [`ListenerHandle`] stops the
    /// loop and removes the socket file.
    #[cfg(unix)]
    pub async fn serve_unix(self, path: impl AsRef<Path>) -> Result<ListenerHandle<PathBuf>> {
        listener::serve_unix(self, path.as_ref()).await
    }
}

/// A handle on a running server: one connection over a stream, or an HTTP
/// server with all of its clients.
///
/// Dropping the handle stops the server, and [`Self::stop`] ends its
/// connections. A [`ListenerHandle`] does the opposite: its listener goes on
/// when the handle drops, and a stop leaves the open connections.
pub struct ServerHandle {
    /// Join handle for the server task.
    handle: JoinHandle<()>,
    /// Token used to signal shutdown to the server.
    shutdown_token: CancellationToken,
    /// Delivers a server notification to the clients.
    fanout: NotificationFanout,
    /// The bound listener address, when the server is bound to a network port.
    ///
    /// `None` for stdio and stream transports, which have no socket address.
    pub bound_addr: Option<String>,
    /// Public HTTP endpoint path, when the server is exposed over HTTP.
    endpoint_path: Option<String>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        // An abandoned handle must not leak its connection loop.
        self.shutdown_token.cancel();
    }
}

impl ServerHandle {
    /// Create a ServerHandle from a transport
    /// This allows using any transport implementation
    pub async fn from_transport(server: Server, transport: Box<dyn Transport>) -> Result<Self> {
        let connection = Connection::open(&server, transport).await?;
        let shared = connection.shared();
        let shutdown_token = CancellationToken::new();
        let task = tokio::spawn(connection.run(shutdown_token.clone()));
        let fanout: NotificationFanout =
            Box::new(move |notification| shared.broadcast(notification));
        Ok(Self::listener(task, shutdown_token, fanout))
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
        Self {
            handle: task,
            shutdown_token,
            fanout,
            bound_addr: None,
            endpoint_path: None,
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
        Self::from_transport(server, transport).await
    }

    /// Stop the server and wait for the background task to finish.
    ///
    /// Handlers see [`ServerCtx::connection_closed`](crate::ServerCtx::connection_closed),
    /// and the responses of those that end within two seconds still go out. The
    /// server aborts the others.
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
    /// A legacy client receives the kinds that the server's capabilities
    /// announce, and a modern client those that its subscriptions ask for.
    pub fn send_server_notification(&self, notification: &ServerNotification) {
        (self.fanout)(notification);
    }
}

/// The authenticated principal of a request.
///
/// A transport that authenticates its requests puts it into their
/// extensions. The state of a request that asks for client input then binds
/// to it, so that only the same principal can send the answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPrincipal(pub String);
