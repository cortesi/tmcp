//! Listeners that serve each connection that they accept.

#[cfg(unix)]
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use std::{future::Future, io, net::SocketAddr};

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use super::Server;
use crate::{Error, Result, transport::StreamTransport};

/// A handle on a listener that serves each connection that it accepts, from
/// [`Server::serve_tcp`] or `Server::serve_unix`.
///
/// `A` is the address of the listener: a socket address, or the path of a
/// socket file. The listener goes on when the handle drops.
pub struct ListenerHandle<A> {
    /// The task that accepts connections.
    task: JoinHandle<()>,
    /// Stops the task.
    stop: CancellationToken,
    /// The address that the listener is bound to.
    pub bound_addr: A,
}

impl<A> ListenerHandle<A> {
    /// Accept the connections of `listener`, and serve each one with `server`
    /// on a task of its own.
    fn start(server: Server, bound_addr: A, listener: impl Accept) -> Self {
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = stopped.cancelled() => return,
                    accepted = listener.next() => accepted,
                };
                match accepted {
                    Ok((stream, peer)) => {
                        tokio::spawn(serve_connection(server.clone(), stream, peer));
                    }
                    Err(error) => error!("Failed to accept connection: {error}"),
                }
            }
        });
        Self {
            task,
            stop,
            bound_addr,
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
async fn serve_connection<S>(server: Server, stream: S, peer: String)
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    info!("New connection from {peer}");
    let transport = StreamTransport::new(stream).with_remote_addr(&peer);
    match server.serve(Box::new(transport)).await {
        Ok(()) => info!("Connection from {peer} closed"),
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
