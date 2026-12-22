//! Connecting to a server, and choosing the era of the connection.

#[cfg(unix)]
use std::path::Path;
use std::{mem, process::Stdio, sync::Arc, time::Duration};

#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    process::{Child, Command},
};
use tracing::{debug, info, warn};

use super::{Client, connection::Connection};
use crate::{
    Error, Result,
    connection::ClientHandler,
    legacy::client::LegacyClient,
    request_handler::ModernMeta,
    schema::{
        ClientRequest, DiscoverResult, Era, ProtocolVersion, ServerDescription,
        legacy::InitializeResult,
    },
    transport::{GenericDuplex, StdioTransport, StreamTransport, TcpClientTransport, Transport},
};

/// How long `init` waits for the answer to its `server/discover` probe before
/// it treats the server as legacy.
pub const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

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
pub struct Established {
    /// The description of the server.
    pub server: ServerDescription,
    /// The protocol version of the connection.
    pub version: ProtocolVersion,
    /// The versions that the server supports, as far as the client knows.
    pub supported: Vec<ProtocolVersion>,
}

/// The answer to a `server/discover` probe.
enum Probe {
    /// A modern server that supports the probed version.
    Modern(Box<DiscoverResult>),
    /// A modern server that refuses the probed version, with the versions
    /// that it supports.
    Refused(Vec<ProtocolVersion>),
    /// No modern answer: the server is legacy.
    Legacy(Error),
}

/// Configures a command for an MCP connection over child standard streams.
fn configure_process_stdio(command: &mut Command) {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
}

impl<C: ClientHandler + 'static> Client<C> {
    /// Connect using the provided transport, without the initialization
    /// handshake. Call [`Self::init`] next. An earlier connection ends first.
    pub async fn connect(&mut self, mut transport: Box<dyn Transport>) -> Result<()> {
        self.disconnect().await;
        transport.connect().await?;
        let stream = transport.framed()?;
        self.connection = Some(Connection::open(
            stream,
            Arc::clone(&self.handler),
            &self.requests,
        ));
        info!("MCP client connected");
        Ok(())
    }

    /// Disconnect the active transport and wait for the connection to end.
    ///
    /// Pending requests terminate with [`Error::ConnectionClosed`]. It is
    /// safe to call this method repeatedly, and the client can connect again
    /// after it returns.
    pub async fn disconnect(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.close().await;
        }
        self.requests.set_modern(None);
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
    /// The [`ClientHandler::on_connect`] callback runs once the era is
    /// established. On a connection that is already initialized, `init` only
    /// describes the server.
    pub async fn init(&mut self) -> Result<ServerDescription> {
        if let Some(server) = self.server() {
            return Ok(server.clone());
        }
        let modern = self.discover().await;
        self.establish(modern).await
    }

    /// Establish the connection from the outcome of [`Self::discover`], with
    /// the legacy handshake when it found no modern server. A failure ends the
    /// connection.
    async fn establish(
        &mut self,
        modern: Result<Option<Established>>,
    ) -> Result<ServerDescription> {
        let result = async {
            let established = match modern? {
                Some(established) => established,
                None => self.handshake().await?,
            };
            let server = established.server.clone();
            let connection = self.connection.as_mut().ok_or(Error::ConnectionClosed)?;
            connection.established = Some(established);
            self.handler.on_connect(&connection.context).await?;
            Ok(server)
        }
        .await;
        if result.is_err() {
            self.disconnect().await;
        }
        result
    }

    /// Run the legacy handshake.
    async fn handshake(&self) -> Result<Established> {
        let versions = self
            .protocol_versions
            .of_era(Era::Legacy)
            .ok_or_else(|| Error::RequiresLegacy("the initialize handshake".to_owned()))?;
        let result: InitializeResult = LegacyClient {
            requests: &self.requests,
        }
        .handshake(&versions, self.capabilities.clone(), self.info.clone())
        .await?;
        let version = result.protocol_version.clone();
        Ok(Established {
            server: result.into(),
            supported: vec![version.clone()],
            version,
        })
    }

    /// Look for a modern server, and make the connection modern when there is
    /// one. Return `None` when the client must use the legacy handshake.
    ///
    /// This is the one place that decides the era of a connection.
    async fn discover(&self) -> Result<Option<Established>> {
        let Some(modern) = self.protocol_versions.of_era(Era::Modern) else {
            return Ok(None);
        };
        let mut version = modern.preferred().clone();
        let mut retried = false;
        loop {
            match self.probe(&version).await? {
                Probe::Modern(mut result) => {
                    let supported = mem::take(&mut result.supported_versions);
                    return Ok(Some(Established {
                        server: ServerDescription::from(*result),
                        version,
                        supported,
                    }));
                }
                Probe::Refused(supported) => match self.shared_version(Era::Modern, &supported) {
                    Some(shared) if !retried => {
                        version = shared;
                        retried = true;
                    }
                    Some(shared) => {
                        return Err(Error::Protocol(format!(
                            "the server refuses the protocol version {shared}, which it lists as \
                             supported"
                        )));
                    }
                    None if self.shared_version(Era::Legacy, &supported).is_some() => {
                        return Ok(None);
                    }
                    None => return Err(self.no_shared_version(&supported)),
                },
                Probe::Legacy(_) if self.protocol_versions.supports_era(Era::Legacy) => {
                    return Ok(None);
                }
                Probe::Legacy(error) => {
                    return Err(Error::Protocol(format!(
                        "the server does not speak a modern MCP version, and this client offers \
                         no legacy version: {error}"
                    )));
                }
            }
        }
    }

    /// Send a `server/discover` probe as a modern client of `version`. An
    /// error is a failure that no fallback repairs.
    async fn probe(&self, version: &ProtocolVersion) -> Result<Probe> {
        self.requests.set_modern(Some(ModernMeta {
            protocol_version: version.clone(),
            client_capabilities: self.capabilities.clone(),
            client_info: Some(self.info.clone()),
            log_level: None,
        }));
        // A client with a legacy fallback waits for the probe at most the
        // discovery timeout; one without sends it as any other request.
        let fallback = self.protocol_versions.supports_era(Era::Legacy);
        let timeout = fallback.then(|| {
            self.requests
                .timeout()
                .map_or(self.discovery_timeout, |timeout| {
                    timeout.min(self.discovery_timeout)
                })
        });
        let result: Result<DiscoverResult> = self
            .requests
            .request(&ClientRequest::discover(), timeout)
            .await;
        let probe = match result {
            Ok(result) if result.supported_versions.contains(version) => {
                return Ok(Probe::Modern(Box::new(result)));
            }
            Ok(result) => Ok(Probe::Refused(result.supported_versions)),
            Err(Error::UnsupportedProtocolVersion { supported, .. }) => Ok(Probe::Refused(
                supported
                    .iter()
                    .map(|version| ProtocolVersion::from(version.as_str()))
                    .collect(),
            )),
            // The server closed its input before it read the probe.
            Err(Error::Io { .. }) => Err(Error::ConnectionClosed),
            // The caller must authorize before any request, of either era.
            Err(
                error @ (Error::HeaderMismatch(_)
                | Error::MissingClientCapability(_)
                | Error::ConnectionClosed
                | Error::AuthorizationFailed { .. }),
            ) => Err(error),
            // Without a fallback, a slow server is not a legacy one.
            Err(error @ Error::Timeout { .. }) if !fallback => Err(error),
            Err(error) => Ok(Probe::Legacy(error)),
        };
        self.requests.set_modern(None);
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

    /// Spawn a process, connect to it over its standard input and output, and
    /// initialize the connection.
    ///
    /// Some legacy servers exit on any request before `initialize`, so they do
    /// not survive the probe of [`Self::init`]. When the process closes its
    /// output on the probe, a client that offers a legacy version starts the
    /// command once more, and uses the legacy handshake.
    pub async fn connect_process(&mut self, mut command: Command) -> Result<SpawnedServer> {
        let mut process = self.spawn_attached(&mut command).await?;
        let mut modern = self.discover().await;
        if self.probe_ended_server(&modern) {
            debug!("The server process ended on the probe; starting it again as a legacy server");
            kill(&mut process).await;
            process = self.spawn_attached(&mut command).await?;
            modern = Ok(None);
        }
        self.establish_child(process, modern).await
    }

    /// Connect to an already-spawned child and initialize the connection.
    ///
    /// The child must have piped standard input and output. This method takes
    /// ownership of those pipes. It kills the child if pipe attachment or
    /// initialization fails.
    ///
    /// Unlike [`Self::connect_process`], it cannot start a legacy server
    /// again that exits on the probe of [`Self::init`].
    pub async fn connect_child(&mut self, process: Child) -> Result<SpawnedServer> {
        let process = self.attach_child(process).await?;
        let mut modern = self.discover().await;
        if self.probe_ended_server(&modern) {
            modern = Err(Error::Transport(
                "the server process closed its output on `server/discover`, as some legacy \
                 servers do; connect with `connect_process`, which can start it again, or offer \
                 only legacy versions"
                    .to_owned(),
            ));
        }
        self.establish_child(process, modern).await
    }

    /// Return whether the server closed the connection on the probe, and may
    /// be a legacy server.
    fn probe_ended_server(&self, modern: &Result<Option<Established>>) -> bool {
        matches!(modern, Err(Error::ConnectionClosed))
            && self.protocol_versions.supports_era(Era::Legacy)
    }

    /// Establish the connection to a child process, and kill the child when
    /// that fails.
    async fn establish_child(
        &mut self,
        mut process: Child,
        modern: Result<Option<Established>>,
    ) -> Result<SpawnedServer> {
        match self.establish(modern).await {
            Ok(server) => Ok(SpawnedServer { process, server }),
            Err(error) => {
                kill(&mut process).await;
                Err(error)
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
        self.spawn_attached(&mut command).await
    }

    /// Spawn a process and attach its standard streams, without
    /// initialization.
    async fn spawn_attached(&mut self, command: &mut Command) -> Result<Child> {
        configure_process_stdio(command);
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
                kill(&mut child).await;
                Err(error)
            }
        }
    }
}

/// Kill a server process that failed to connect, and wait for its end.
async fn kill(process: &mut Child) {
    if let Err(error) = process.kill().await {
        warn!("Failed to kill the server process: {error}");
    }
}
