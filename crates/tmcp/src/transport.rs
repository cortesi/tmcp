use std::{
    io,
    pin::Pin,
    result::Result as StdResult,
    task::{Context, Poll},
};

use async_trait::async_trait;
use futures::{Sink, Stream};
use http::Extensions;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf, Stdin, Stdout, stdin, stdout},
    net::TcpStream,
};
use tokio_util::codec::Framed;
use tracing::info;

use crate::{
    Error, Result,
    codec::{Frame, JsonRpcCodec},
    schema::JSONRPCMessage,
};
/// The hooks of a transport whose requests each have a stream of their own,
/// for the HTTP transport of `tmcp-http`. Not a stable API.
#[doc(hidden)]
pub use crate::{
    jsonrpc::{error_response, notification_message},
    legacy::stream::RequestStream,
    server::{
        NotificationFanout,
        endpoint::{ModernEndpoint, ModernRequest, ParamHeaders},
    },
};

/// A received JSON-RPC message plus transport-specific metadata.
///
/// A transport that fails one request, and not the connection, answers it
/// with an error response of its own and an [`Error`] in `extensions`. The
/// client then fails the request with that error in place of the response.
pub struct IncomingMessage {
    /// The decoded JSON-RPC payload.
    pub message: JSONRPCMessage,
    /// Per-message transport metadata.
    pub extensions: Extensions,
}

/// Transport trait for different connection types.
#[async_trait]
pub trait Transport: Send + Sync {
    /// Connect to the transport.
    async fn connect(&mut self) -> Result<()>;

    /// Get a framed stream for reading/writing JSON-RPC messages.
    fn framed(self: Box<Self>) -> Result<Box<dyn TransportStream>>;

    /// Return the address of the peer: "stdio" for a stdio connection, the
    /// address of a network connection, and "unknown" for a stream without
    /// one.
    fn remote_addr(&self) -> String {
        "unknown".to_string()
    }
}

/// Trait for a bidirectional stream of JSON-RPC messages.
///
/// A sink that cannot carry one message, because it is too large, refuses it
/// with [`Error::InvalidMessageFormat`] and stays usable: the message fails or
/// is dropped alone, and the connection goes on. Every other error of the sink
/// means that the transport failed.
pub trait TransportStream:
    Stream<Item = Result<IncomingMessage>> + Sink<JSONRPCMessage, Error = Error> + Send + Unpin
{
}

/// A generic duplex wrapper for combining separate AsyncRead and AsyncWrite
/// streams.
pub struct GenericDuplex<R, W> {
    /// Reader half.
    reader: R,
    /// Writer half.
    writer: W,
}

/// Duplex wrapper for stdin/stdout, used by stdio transport.
type StdioDuplex = GenericDuplex<Stdin, Stdout>;

impl<R, W> GenericDuplex<R, W>
where
    R: AsyncRead,
{
    /// Create a new duplex wrapper from reader and writer halves.
    pub fn new(reader: R, writer: W) -> Self {
        Self { reader, writer }
    }
}

impl<R, W> AsyncRead for GenericDuplex<R, W>
where
    R: AsyncRead + Unpin,
    W: Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl<R, W> AsyncWrite for GenericDuplex<R, W>
where
    R: Unpin,
    W: AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

/// Adapter that adds empty extensions to codec-decoded messages.
struct FramedTransport<T> {
    /// Underlying framed transport.
    inner: Framed<T, JsonRpcCodec>,
}

impl<T> FramedTransport<T>
where
    T: AsyncRead + AsyncWrite + Send + Unpin,
{
    /// Create a new framed transport adapter.
    fn new(stream: T) -> Self {
        Self {
            inner: Framed::new(stream, JsonRpcCodec::default()),
        }
    }
}

impl<T> Stream for FramedTransport<T>
where
    T: AsyncRead + AsyncWrite + Send + Unpin,
{
    type Item = Result<IncomingMessage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(Frame::Message(message)))) => {
                Poll::Ready(Some(Ok(IncomingMessage {
                    message,
                    extensions: Extensions::new(),
                })))
            }
            // Report a consumed malformed line without ending the stream.
            Poll::Ready(Some(Ok(Frame::Malformed(malformed)))) => {
                Poll::Ready(Some(Err(Error::MalformedMessage(malformed))))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T> Sink<JSONRPCMessage> for FramedTransport<T>
where
    T: AsyncRead + AsyncWrite + Send + Unpin,
{
    type Error = Error;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<StdResult<(), Self::Error>> {
        <Framed<T, JsonRpcCodec> as Sink<JSONRPCMessage>>::poll_ready(Pin::new(&mut self.inner), cx)
            .map_err(Error::from)
    }

    fn start_send(mut self: Pin<&mut Self>, item: JSONRPCMessage) -> StdResult<(), Self::Error> {
        <Framed<T, JsonRpcCodec> as Sink<JSONRPCMessage>>::start_send(
            Pin::new(&mut self.inner),
            item,
        )
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<StdResult<(), Self::Error>> {
        <Framed<T, JsonRpcCodec> as Sink<JSONRPCMessage>>::poll_flush(Pin::new(&mut self.inner), cx)
            .map_err(Error::from)
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<StdResult<(), Self::Error>> {
        <Framed<T, JsonRpcCodec> as Sink<JSONRPCMessage>>::poll_close(Pin::new(&mut self.inner), cx)
            .map_err(Error::from)
    }
}

impl<T> TransportStream for FramedTransport<T> where T: AsyncRead + AsyncWrite + Send + Unpin {}

/// Standard I/O transport using stdin/stdout.
#[derive(Default)]
pub struct StdioTransport;

#[async_trait]
impl Transport for StdioTransport {
    async fn connect(&mut self) -> Result<()> {
        info!("Stdio transport ready");
        Ok(())
    }

    fn framed(self: Box<Self>) -> Result<Box<dyn TransportStream>> {
        let stdin = stdin();
        let stdout = stdout();
        let duplex = StdioDuplex::new(stdin, stdout);
        Ok(Box::new(FramedTransport::new(duplex)))
    }

    fn remote_addr(&self) -> String {
        "stdio".to_string()
    }
}

/// TCP client transport for outgoing network connections.
pub struct TcpClientTransport {
    /// Remote address to connect to.
    addr: String,
    /// Connected TCP stream, once established.
    stream: Option<TcpStream>,
}

impl TcpClientTransport {
    /// Create a new TCP client transport for the provided address.
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            stream: None,
        }
    }
}

/// Wrapper to turn any AsyncRead + AsyncWrite stream into a Transport.
pub struct StreamTransport<S> {
    /// Underlying stream used for framed JSON-RPC I/O.
    stream: Option<S>,
    /// The address of the peer, when it is known.
    remote_addr: Option<String>,
}

impl<S> StreamTransport<S> {
    /// Create a transport over an existing stream.
    pub fn new(stream: S) -> Self {
        Self {
            stream: Some(stream),
            remote_addr: None,
        }
    }

    /// Set the address of the peer.
    pub fn with_remote_addr(mut self, remote_addr: impl Into<String>) -> Self {
        self.remote_addr = Some(remote_addr.into());
        self
    }
}

#[async_trait]
impl Transport for TcpClientTransport {
    async fn connect(&mut self) -> Result<()> {
        info!("Connecting to TCP endpoint: {}", self.addr);
        let stream = TcpStream::connect(&self.addr).await?;
        self.stream = Some(stream);
        Ok(())
    }

    fn framed(self: Box<Self>) -> Result<Box<dyn TransportStream>> {
        let stream = self.stream.ok_or(Error::ConnectionClosed)?;
        Ok(Box::new(FramedTransport::new(stream)))
    }

    fn remote_addr(&self) -> String {
        self.addr.clone()
    }
}

#[async_trait]
impl<S> Transport for StreamTransport<S>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static,
{
    async fn connect(&mut self) -> Result<()> {
        // Stream transports are already connected
        Ok(())
    }

    fn framed(self: Box<Self>) -> Result<Box<dyn TransportStream>> {
        let stream = self.stream.ok_or(Error::ConnectionClosed)?;
        Ok(Box::new(FramedTransport::new(stream)))
    }

    fn remote_addr(&self) -> String {
        self.remote_addr
            .clone()
            .unwrap_or_else(|| "unknown".to_owned())
    }
}

#[cfg(test)]
pub use test_transport::TestTransport;

/// An in-memory transport pair for the unit tests of the crate.
#[cfg(test)]
pub mod test_transport {
    use std::{
        mem,
        pin::Pin,
        result::Result as StdResult,
        task::{Context, Poll},
    };

    use http::Extensions;
    use tokio::sync::mpsc;

    use super::*;
    use crate::codec::check_length;

    /// Test transport for unit testing.
    pub struct TestTransport {
        sender: mpsc::UnboundedSender<JSONRPCMessage>,
        receiver: mpsc::UnboundedReceiver<JSONRPCMessage>,
        /// The length of a message, in bytes of JSON, from which on the
        /// transport refuses it.
        limit: usize,
    }

    impl TestTransport {
        /// Create a pair of connected test transports.
        pub fn create_pair() -> (Box<dyn Transport>, Box<dyn Transport>) {
            Self::create_pair_with_limit(usize::MAX)
        }

        /// Create a pair that refuses each message of `limit` bytes or more,
        /// as the codec does at its frame limit.
        pub fn create_pair_with_limit(limit: usize) -> (Box<dyn Transport>, Box<dyn Transport>) {
            let (tx1, rx1) = mpsc::unbounded_channel();
            let (tx2, rx2) = mpsc::unbounded_channel();

            let transport1 = Box::new(Self {
                sender: tx2,
                receiver: rx1,
                limit,
            });

            let transport2 = Box::new(Self {
                sender: tx1,
                receiver: rx2,
                limit,
            });

            (transport1, transport2)
        }
    }

    #[async_trait]
    impl Transport for TestTransport {
        async fn connect(&mut self) -> Result<()> {
            Ok(())
        }

        fn framed(self: Box<Self>) -> Result<Box<dyn TransportStream>> {
            Ok(Box::new(TestTransportStream {
                sender: Some(self.sender),
                written: Vec::new(),
                receiver: self.receiver,
                limit: self.limit,
            }))
        }
    }

    struct TestTransportStream {
        /// Where the messages go, until the sink closes.
        sender: Option<mpsc::UnboundedSender<JSONRPCMessage>>,
        /// The messages that no flush has delivered yet.
        written: Vec<JSONRPCMessage>,
        receiver: mpsc::UnboundedReceiver<JSONRPCMessage>,
        limit: usize,
    }

    impl Stream for TestTransportStream {
        type Item = Result<IncomingMessage>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.receiver.poll_recv(cx) {
                Poll::Ready(Some(message)) => Poll::Ready(Some(Ok(IncomingMessage {
                    message,
                    extensions: Extensions::new(),
                }))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    impl Sink<JSONRPCMessage> for TestTransportStream {
        type Error = Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<StdResult<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(
            mut self: Pin<&mut Self>,
            item: JSONRPCMessage,
        ) -> StdResult<(), Self::Error> {
            check_length(&item, serde_json::to_vec(&item)?.len(), self.limit)?;
            self.written.push(item);
            Ok(())
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<StdResult<(), Self::Error>> {
            let sender = self.sender.clone().ok_or(Error::ConnectionClosed)?;
            for message in mem::take(&mut self.written) {
                sender.send(message).map_err(|_| Error::ConnectionClosed)?;
            }
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<StdResult<(), Self::Error>> {
            let flushed = self.as_mut().poll_flush(cx);
            self.sender = None;
            flushed
        }
    }

    impl TransportStream for TestTransportStream {}
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;

    use super::*;

    #[tokio::test]
    async fn test_tcp_client_transport_creation() {
        let transport = TcpClientTransport::new("localhost:8080");
        assert_eq!(transport.addr, "localhost:8080");
    }

    #[tokio::test]
    async fn test_generic_duplex() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Create two pairs of duplex streams
        let (reader1, writer1) = duplex(64);
        let (reader2, writer2) = duplex(64);

        // Create GenericDuplex instances that cross-connect
        let mut duplex1 = GenericDuplex::new(reader1, writer2);
        let mut duplex2 = GenericDuplex::new(reader2, writer1);

        // Test writing from duplex1 and reading from duplex2
        let data = b"Hello, world!";
        duplex1.write_all(data).await.unwrap();
        duplex1.flush().await.unwrap();

        let mut buf = vec![0u8; data.len()];
        duplex2.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, data);

        // Test the reverse direction
        let data2 = b"Response!";
        duplex2.write_all(data2).await.unwrap();
        duplex2.flush().await.unwrap();

        let mut buf2 = vec![0u8; data2.len()];
        duplex1.read_exact(&mut buf2).await.unwrap();
        assert_eq!(&buf2, data2);
    }
}
