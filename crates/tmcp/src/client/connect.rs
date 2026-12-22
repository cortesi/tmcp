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

/// How long a client without a request timeout waits for the answer of a
/// process that it starts to its probe: some legacy servers ignore it.
const PROCESS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);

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

/// What a client finds out about a server before any handshake.
enum Discovery {
    /// The server is modern, and the connection is established.
    Modern(Box<Established>),
    /// The client must use the legacy handshake. The error is what the server
    /// answered to the probe, if the client sent one and the answer named no
    /// versions.
    Legacy(Option<Error>),
}

/// A server process that is killed when it drops, until
/// [`release`](Self::release) gives it to the caller.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    /// Give the process away.
    fn release(mut self) -> Child {
        self.0.take().expect("only `release` takes the process")
    }

    /// Kill the process, and wait for its end.
    async fn kill(mut self) {
        // It stays in the guard, in case the caller drops this future.
        if let Some(process) = &mut self.0
            && let Err(error) = process.kill().await
        {
            warn!("Failed to kill the server process: {error}");
        }
        self.0 = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // The process can have ended already.
        if let Some(process) = &mut self.0
            && let Err(error) = process.start_kill()
        {
            debug!("Failed to kill the server process: {error}");
        }
    }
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
    /// `initialize` when the client offers a legacy version. A failure of the
    /// transport does not: it says nothing about the server.
    ///
    /// The [`ClientHandler::on_connect`] callback runs once the era is
    /// established. On a connection that is already initialized, `init` only
    /// describes the server.
    pub async fn init(&mut self) -> Result<ServerDescription> {
        if let Some(server) = self.server() {
            return Ok(server.clone());
        }
        let timeout = self.discovery_timeout.or_else(|| {
            // A client that waits less for each request also waits less here.
            let request = self.requests.timeout();
            Some(request.map_or(DEFAULT_DISCOVERY_TIMEOUT, |request| {
                request.min(DEFAULT_DISCOVERY_TIMEOUT)
            }))
        });
        let (established, reason) = self.negotiate(timeout).await;
        self.establish(established.map_err(|error| explain(error, reason)))
            .await
    }

    /// Agree on the protocol with the server: probe for a modern one, for at
    /// most `timeout`, and run the legacy handshake when there is none. The
    /// second value is what a server without a modern answer said to the
    /// probe.
    async fn negotiate(&self, timeout: Option<Duration>) -> (Result<Established>, Option<Error>) {
        let reason = match self.discover(timeout).await {
            Ok(Discovery::Modern(established)) => return (Ok(*established), None),
            Ok(Discovery::Legacy(reason)) => reason,
            Err(error) => return (Err(error), None),
        };
        let mut established = self.handshake().await;
        // A modern server that was too slow for the probe answers now.
        if let Err(Error::UnsupportedProtocolVersion { supported, .. }) = &established
            && self
                .shared_version(Era::Modern, &versions_of(supported))
                .is_some()
            && let Ok(Discovery::Modern(modern)) = self.discover(timeout).await
        {
            established = Ok(*modern);
        }
        (established, reason)
    }

    /// Finish the connection once the client and the server agree on the
    /// protocol. A failure ends the connection.
    async fn establish(&mut self, established: Result<Established>) -> Result<ServerDescription> {
        let result = async {
            let established = established?;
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

    /// Run the legacy handshake. A server that has closed its input gives
    /// [`Error::ConnectionClosed`].
    async fn handshake(&self) -> Result<Established> {
        let versions = self
            .protocol_versions
            .of_era(Era::Legacy)
            .ok_or_else(|| Error::RequiresLegacy("the initialize handshake".to_owned()))?;
        let result: InitializeResult = LegacyClient {
            requests: &self.requests,
        }
        .handshake(&versions, self.capabilities.clone(), self.info.clone())
        .await
        .map_err(closed_input)?;
        let version = result.protocol_version.clone();
        Ok(Established {
            server: result.into(),
            supported: vec![version.clone()],
            version,
        })
    }

    /// Look for a modern server, and make the connection modern when there is
    /// one. A client with a legacy fallback waits at most `timeout` for each
    /// answer, or the default deadline of a request for `None`.
    ///
    /// This is the one place that decides the era of a connection.
    async fn discover(&self, timeout: Option<Duration>) -> Result<Discovery> {
        let Some(modern) = self.protocol_versions.of_era(Era::Modern) else {
            return Ok(Discovery::Legacy(None));
        };
        let mut version = modern.preferred().clone();
        let mut retried = false;
        loop {
            match self.probe(&version, timeout).await? {
                Probe::Modern(mut result) => {
                    let supported = mem::take(&mut result.supported_versions);
                    return Ok(Discovery::Modern(Box::new(Established {
                        server: ServerDescription::from(*result),
                        version,
                        supported,
                    })));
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
                        return Ok(Discovery::Legacy(None));
                    }
                    None => return Err(self.no_shared_version(&supported)),
                },
                Probe::Legacy(error) if self.protocol_versions.supports_era(Era::Legacy) => {
                    return Ok(Discovery::Legacy(Some(error)));
                }
                Probe::Legacy(Error::MethodNotFound(message)) => {
                    return Err(Error::Protocol(format!(
                        "the server does not speak a modern MCP version, and this client offers \
                         no legacy version: {message}"
                    )));
                }
                // The server can also refuse this client.
                Probe::Legacy(error) => return Err(error),
            }
        }
    }

    /// Send a `server/discover` probe as a modern client of `version`. An
    /// error is a failure that no fallback repairs.
    async fn probe(&self, version: &ProtocolVersion, timeout: Option<Duration>) -> Result<Probe> {
        self.requests.set_modern(Some(ModernMeta {
            protocol_version: version.clone(),
            client_capabilities: self.capabilities.clone(),
            client_info: Some(self.info.clone()),
            log_level: None,
        }));
        // Without a fallback, the probe is a request like any other.
        let fallback = self.protocol_versions.supports_era(Era::Legacy);
        let result: Result<DiscoverResult> = self
            .requests
            .request(&ClientRequest::discover(), timeout.filter(|_| fallback))
            .await
            .map_err(closed_input);
        let probe = match result {
            Ok(result) if result.supported_versions.contains(version) => {
                return Ok(Probe::Modern(Box::new(result)));
            }
            Ok(result) => Ok(Probe::Refused(result.supported_versions)),
            Err(Error::UnsupportedProtocolVersion { supported, .. }) => {
                Ok(Probe::Refused(versions_of(&supported)))
            }
            // The caller must authorize before any request, of either era, and
            // a failed transport says nothing about the era.
            Err(
                error @ (Error::HeaderMismatch(_)
                | Error::MissingClientCapability(_)
                | Error::ConnectionClosed
                | Error::Transport(_)
                | Error::AuthorizationFailed { .. }),
            ) => Err(error),
            Err(error @ Error::Timeout { .. }) if fallback => {
                warn!(
                    "The server did not answer `server/discover`, so the client treats it as a \
                     legacy server. A slow server needs a longer discovery timeout: {error}"
                );
                Ok(Probe::Legacy(error))
            }
            // Without a fallback, a slow server is not a legacy one.
            Err(error @ Error::Timeout { .. }) => Err(error),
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
    /// output on the probe or after it, a client that offers a legacy version
    /// starts the command once more, and uses the legacy handshake.
    ///
    /// The probe waits as long as any other request, because a command can
    /// take long to start, or 60 seconds for a client without a request
    /// timeout. [`Self::with_discovery_timeout`] sets another time.
    ///
    /// Dropping the future kills the process.
    pub async fn connect_process(&mut self, mut command: Command) -> Result<SpawnedServer> {
        let mut process = self.spawn_attached(&mut command).await?;
        let (mut established, reason) = self.negotiate(self.process_discovery_timeout()).await;
        if self.probe_ended_server(&established) {
            debug!("The server process ended on the probe; starting it again as a legacy server");
            process.kill().await;
            process = self.spawn_attached(&mut command).await?;
            established = self.handshake().await;
        }
        let established = established.map_err(|error| explain(error, reason));
        self.establish_child(process, established).await
    }

    /// Connect to an already-spawned child and initialize the connection.
    ///
    /// The child must have piped standard input and output. This method takes
    /// ownership of those pipes. It kills the child if pipe attachment or
    /// initialization fails, or if the future drops.
    ///
    /// The probe of [`Self::init`] waits as in [`Self::connect_process`].
    /// Unlike that method, this one cannot start a legacy server again that
    /// exits on the probe.
    pub async fn connect_child(&mut self, process: Child) -> Result<SpawnedServer> {
        let process = self.attach_child(ChildGuard(Some(process))).await?;
        let (established, reason) = self.negotiate(self.process_discovery_timeout()).await;
        let ended = self.probe_ended_server(&established);
        let established = established.map_err(|error| match explain(error, reason) {
            Error::ConnectionClosed if ended => Error::Transport(
                "the server process closed its output on `server/discover`, as some legacy \
                 servers do; connect with `connect_process`, which can start it again, or offer \
                 only legacy versions"
                    .to_owned(),
            ),
            error => error,
        });
        self.establish_child(process, established).await
    }

    /// Return the limit of the probe of a process, or `None` for the request
    /// timeout.
    fn process_discovery_timeout(&self) -> Option<Duration> {
        let unlimited = self.requests.timeout().is_none();
        self.discovery_timeout
            .or(unlimited.then_some(PROCESS_DISCOVERY_TIMEOUT))
    }

    /// Return whether the server closed the connection on the probe or after
    /// it, and may be a legacy server.
    fn probe_ended_server(&self, established: &Result<Established>) -> bool {
        matches!(established, Err(Error::ConnectionClosed))
            && self.protocol_versions.supports_era(Era::Modern)
            && self.protocol_versions.supports_era(Era::Legacy)
    }

    /// Establish the connection to a child process, and kill the child when
    /// that fails.
    async fn establish_child(
        &mut self,
        process: ChildGuard,
        established: Result<Established>,
    ) -> Result<SpawnedServer> {
        match self.establish(established).await {
            Ok(server) => Ok(SpawnedServer {
                process: process.release(),
                server,
            }),
            Err(error) => {
                process.kill().await;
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
        let process = self.spawn_attached(&mut command).await?;
        Ok(process.release())
    }

    /// Spawn a process and attach its standard streams, without
    /// initialization.
    async fn spawn_attached(&mut self, command: &mut Command) -> Result<ChildGuard> {
        configure_process_stdio(command);
        let child = command
            .spawn()
            .map_err(|error| Error::Transport(format!("Failed to spawn process: {error}")))?;
        self.attach_child(ChildGuard(Some(child))).await
    }

    /// Attaches a child's piped standard streams without initialization.
    async fn attach_child(&mut self, mut child: ChildGuard) -> Result<ChildGuard> {
        let pipes = child
            .0
            .as_mut()
            .map(|child| (child.stdin.take(), child.stdout.take()));
        let attached = match pipes {
            Some((Some(stdin), Some(stdout))) => self.connect_stream_raw(stdout, stdin).await,
            _ => Err(Error::Transport(
                "the server process has no piped stdin and stdout".to_owned(),
            )),
        };
        match attached {
            Ok(()) => Ok(child),
            Err(error) => {
                child.kill().await;
                Err(error)
            }
        }
    }
}

/// Return the versions with the names `names`.
fn versions_of(names: &[String]) -> Vec<ProtocolVersion> {
    let version = |name: &String| ProtocolVersion::from(name.as_str());
    names.iter().map(version).collect()
}

/// Map the failure to write to a server that closed its input: it is the end
/// of the connection.
fn closed_input(error: Error) -> Error {
    match error {
        Error::Io { .. } => Error::ConnectionClosed,
        error => error,
    }
}

/// Return the error of a failed connection, given what the server answered to
/// the probe. A server that refuses a client says why in its first answer, and
/// closes the connection.
fn explain(error: Error, reason: Option<Error>) -> Error {
    match (error, reason) {
        (Error::ConnectionClosed, Some(Error::Timeout { .. } | Error::MethodNotFound(_))) => {
            Error::ConnectionClosed
        }
        (Error::ConnectionClosed, Some(reason)) => reason,
        (error, _) => error,
    }
}
