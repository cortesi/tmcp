//! Listeners that serve each connection that they accept.

#[cfg(unix)]
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use std::{
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    task::JoinHandle,
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use super::{Server, connection::Connection, dispatch::Shared};
use crate::{Error, Result, schema::ServerNotification, transport::StreamTransport};

/// How long a listener waits after a failure to accept, such as too many open
/// files, which the next attempt would meet again.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// The open connections of a listener.
#[derive(Clone, Default)]
struct Connections(Arc<Mutex<Vec<Weak<Shared>>>>);

impl Connections {
    /// Return the state of each open connection, and forget the others.
    fn open(&self) -> Vec<Arc<Shared>> {
        let mut open = Vec::new();
        self.0
            .lock()
            .expect("listener connections lock")
            .retain(|connection| {
                let shared = connection.upgrade();
                let shared = shared.filter(|shared| !shared.closed.is_cancelled());
                let is_open = shared.is_some();
                open.extend(shared);
                is_open
            });
        open
    }

    /// Add a connection, and forget those that have ended.
    fn add(&self, shared: &Arc<Shared>) {
        self.open();
        let mut connections = self.0.lock().expect("listener connections lock");
        connections.push(Arc::downgrade(shared));
    }
}

/// A handle on a listener that serves each connection that it accepts, from
/// [`Server::serve_tcp`] or `Server::serve_unix`.
///
/// `A` is the address of the listener: a socket address, or the path of a
/// socket file.
///
/// Dropping the handle detaches the listener, which goes on, and
/// [`Self::stop`] leaves the open connections. A
/// [`ServerHandle`](crate::ServerHandle) does the opposite: dropping it stops
/// the server, and a stop ends its connections.
pub struct ListenerHandle<A> {
    /// The task that accepts connections.
    task: JoinHandle<()>,
    /// Stops the task.
    stop: CancellationToken,
    /// The connections that are open.
    connections: Connections,
    /// The address that the listener is bound to.
    pub bound_addr: A,
}

impl<A> ListenerHandle<A> {
    /// Accept the connections of `listener`, and serve each one with `server`
    /// on a task of its own.
    fn start(server: Server, bound_addr: A, listener: impl Accept) -> Self {
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let connections = Connections::default();
        let accepted_connections = connections.clone();
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = stopped.cancelled() => return,
                    accepted = listener.next() => accepted,
                };
                match accepted {
                    Ok((stream, peer)) => {
                        let connections = accepted_connections.clone();
                        tokio::spawn(serve_connection(server.clone(), stream, peer, connections));
                    }
                    Err(error) => {
                        error!("Failed to accept connection: {error}");
                        tokio::select! {
                            () = stopped.cancelled() => return,
                            () = sleep(ACCEPT_RETRY) => {}
                        }
                    }
                }
            }
        });
        Self {
            task,
            stop,
            connections,
            bound_addr,
        }
    }

    /// Send a server notification to the clients of the open connections.
    ///
    /// A legacy client receives the kinds that the server's capabilities
    /// announce, and a modern client those that its subscriptions ask for.
    pub fn send_server_notification(&self, notification: &ServerNotification) {
        for connection in self.connections.open() {
            connection.broadcast(notification);
        }
    }

    /// Stop accepting connections, and wait until the listener is closed.
    /// A socket file is then gone.
    ///
    /// The open connections go on until their clients disconnect.
    pub async fn stop(self) -> Result<()> {
        self.stop.cancel();
        self.task
            .await
            .map_err(|error| Error::InternalError(format!("the listener failed: {error}")))
    }
}

/// A bound listener.
trait Accept: Send + Sync + 'static {
    /// The stream of an accepted connection.
    type Stream: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static;

    /// Accept the next connection, and return the address of its peer.
    fn next(&self) -> impl Future<Output = io::Result<(Self::Stream, String)>> + Send;
}

impl Accept for TcpListener {
    type Stream = TcpStream;

    async fn next(&self) -> io::Result<(TcpStream, String)> {
        let (stream, peer) = self.accept().await?;
        Ok((stream, peer.to_string()))
    }
}

/// A listener on a socket file, which it removes when it closes.
#[cfg(unix)]
struct SocketFile {
    /// The listener.
    listener: UnixListener,
    /// The path of the file.
    path: PathBuf,
}

#[cfg(unix)]
impl Accept for SocketFile {
    type Stream = UnixStream;

    async fn next(&self) -> io::Result<(UnixStream, String)> {
        let (stream, _) = self.listener.accept().await?;
        Ok((stream, self.path.display().to_string()))
    }
}

#[cfg(unix)]
impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            error!("Failed to remove {}: {error}", self.path.display());
        }
    }
}

/// Serve one accepted connection.
async fn serve_connection<S>(server: Server, stream: S, peer: String, connections: Connections)
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    info!("New connection from {peer}");
    let transport = StreamTransport::new(stream).with_remote_addr(&peer);
    match Connection::open(&server, Box::new(transport)).await {
        Ok(connection) => {
            connections.add(&connection.shared());
            connection.run(CancellationToken::new()).await;
            info!("Connection from {peer} closed");
        }
        Err(error) => error!("Error handling connection from {peer}: {error}"),
    }
}

/// Serve the TCP connections on `addr`.
pub async fn serve_tcp(
    server: Server,
    addr: impl ToSocketAddrs,
) -> Result<ListenerHandle<SocketAddr>> {
    let listener = TcpListener::bind(addr).await?;
    let bound_addr = listener.local_addr()?;
    info!("MCP server listening on {bound_addr}");
    Ok(ListenerHandle::start(server, bound_addr, listener))
}

/// Serve the connections on a new socket file at `path`.
#[cfg(unix)]
pub async fn serve_unix(server: Server, path: &Path) -> Result<ListenerHandle<PathBuf>> {
    let file = SocketFile {
        listener: UnixListener::bind(path)?,
        path: path.to_path_buf(),
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    info!("MCP server listening on {}", path.display());
    Ok(ListenerHandle::start(server, path.to_path_buf(), file))
}

#[cfg(test)]
mod tests {
    use std::{
        io::Error as IoError,
        sync::atomic::{AtomicU32, Ordering},
    };

    use async_trait::async_trait;
    use tokio::io::DuplexStream;

    use super::*;
    use crate::{ServerCtx, ServerHandler, schema::ServerDescription};

    /// A listener that cannot accept a connection, and counts the attempts.
    struct Exhausted(Arc<AtomicU32>);

    impl Accept for Exhausted {
        type Stream = DuplexStream;

        async fn next(&self) -> io::Result<(DuplexStream, String)> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(IoError::other("too many open files"))
        }
    }

    /// A server without features.
    struct Bare;

    #[async_trait]
    impl ServerHandler for Bare {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("bare"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_listener_waits_after_a_failure_to_accept() {
        let attempts = Arc::new(AtomicU32::new(0));
        let listener = Exhausted(Arc::clone(&attempts));
        let handle = ListenerHandle::start(Server::new(|| Bare), (), listener);
        sleep(ACCEPT_RETRY * 10).await;
        handle.stop().await.expect("stop");
        assert!((9..=11).contains(&attempts.load(Ordering::Relaxed)));
    }
}
