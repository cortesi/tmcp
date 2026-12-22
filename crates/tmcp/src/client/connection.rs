//! The connection of a client: one task reads the transport, and one task
//! writes what no caller waits for.

use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::{SubscriptionRegistry, connect::Established};
use crate::{
    Error, Result,
    connection::ClientHandler,
    context::ClientCtx,
    jsonrpc::{create_jsonrpc_notification, parse_typed_notification},
    legacy::client::{send_response, serve_request},
    request_handler::{RequestHandler, TransportSink},
    schema::{
        ClientNotification, JSONRPCMessage, JSONRPCNotification, JSONRPCRequest, JSONRPCResponse,
        MalformedMessage, RequestId, ServerNotification,
    },
    transport::{IncomingMessage, TransportStream},
};

/// Maximum number of queued outbound client notifications before backpressure
/// applies.
const CLIENT_NOTIFICATION_BUFFER: usize = 64;

/// A connection to a server. Dropping it closes the transport, also while a
/// request or a subscription outlives the client; such a request then fails.
pub struct Connection {
    /// The context of the handler calls that answer no server request.
    pub context: ClientCtx,
    /// The subscriptions of the connection.
    pub subscriptions: Arc<SubscriptionRegistry>,
    /// What the client learned from the server, after `init`.
    pub established: Option<Established>,
    /// Tells the read task to end the connection.
    closed: CancellationToken,
    /// The task that reads the transport.
    reader: JoinHandle<()>,
}

impl Connection {
    /// Start a connection over `stream`. The requests of `requests` go to it
    /// until it ends.
    pub fn open<C: ClientHandler + 'static>(
        stream: Box<dyn TransportStream>,
        handler: Arc<C>,
        requests: &RequestHandler,
    ) -> Self {
        let (sink, incoming) = stream.split();
        let sink = Arc::new(Mutex::new(sink));
        requests.set_transport(Arc::clone(&sink));

        let (notification_tx, notification_rx) = mpsc::channel(CLIENT_NOTIFICATION_BUFFER);
        // The cancellations have their own queue without a bound, so a full
        // notification queue cannot strand remote work.
        let (cancel_tx, cancel_rx) = mpsc::unbounded_channel();
        requests.set_cancellations(Some(cancel_tx));

        let context = ClientCtx::new(notification_tx);
        let subscriptions = Arc::<SubscriptionRegistry>::default();
        let closed = CancellationToken::new();
        tokio::spawn(write_messages(
            sink,
            closed.clone(),
            notification_rx,
            cancel_rx,
        ));
        let reader = Reader {
            handler,
            context: context.clone(),
            end: ConnectionEnd {
                requests: requests.clone(),
                subscriptions: Arc::clone(&subscriptions),
                closed: closed.clone(),
            },
        };
        Self {
            context,
            subscriptions,
            established: None,
            closed,
            reader: tokio::spawn(reader.run(incoming)),
        }
    }

    /// Close the connection, and wait until it has ended and the shutdown
    /// callback of the handler has run.
    pub async fn close(mut self) {
        self.closed.cancel();
        (&mut self.reader).await.ok();
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

/// Ends a connection when it drops, however the read task stops.
struct ConnectionEnd {
    /// The requests of the client, which hold the sending half of the
    /// transport.
    requests: RequestHandler,
    /// The subscriptions of the connection.
    subscriptions: Arc<SubscriptionRegistry>,
    /// Tells the write task and the handlers of server requests that the
    /// connection ended. The write task also cancels it when it fails.
    closed: CancellationToken,
}

impl Drop for ConnectionEnd {
    fn drop(&mut self) {
        self.closed.cancel();
        self.requests.shutdown();
        self.subscriptions.close();
    }
}

/// The read task of a connection. It never waits for a send: the server may
/// not read again before the client does.
struct Reader<C> {
    /// The handler of the client.
    handler: Arc<C>,
    /// The connection context.
    context: ClientCtx,
    /// The end of the connection.
    end: ConnectionEnd,
}

impl<C: ClientHandler + 'static> Reader<C> {
    /// Run the read task: the connection, its end, and the shutdown callback.
    async fn run(self, incoming: impl StreamExt<Item = Result<IncomingMessage>> + Unpin) {
        self.read(incoming).await;
        let Self {
            handler,
            context,
            end,
        } = self;
        drop(end);
        if let Err(e) = handler.on_shutdown(&context).await {
            error!("Error during client shutdown: {}", e);
        }
    }

    /// Read the messages of the server until the connection ends.
    async fn read(&self, mut incoming: impl StreamExt<Item = Result<IncomingMessage>> + Unpin) {
        loop {
            let message = tokio::select! {
                message = incoming.next() => message,
                () = self.end.closed.cancelled() => break,
            };
            match message {
                Some(Ok(message)) => tokio::select! {
                    biased;
                    () = self.receive(message) => {}
                    // The handler can take any time for a notification.
                    () = self.end.closed.cancelled() => break,
                },
                Some(Err(Error::MalformedMessage(malformed))) => self.refuse(malformed),
                Some(Err(e)) => {
                    error!("Error receiving message: {}", e);
                    break;
                }
                None => {
                    info!("Server disconnected");
                    break;
                }
            }
        }
    }

    /// Answer a malformed request of a legacy server, and drop every other
    /// malformed message.
    fn refuse(&self, malformed: MalformedMessage) {
        warn!("Malformed JSON-RPC message: {malformed}");
        if let Some(response) = malformed.response
            && response.id.is_some()
            && !self.end.requests.is_modern()
        {
            // On its own task, because the read task sends nothing.
            tokio::spawn(send_response(
                self.end.requests.clone(),
                self.end.closed.clone().cancelled_owned(),
                JSONRPCResponse::Error(*response),
            ));
        }
    }

    /// Serve a request of a legacy server.
    fn serve(&self, request: JSONRPCRequest) {
        let requests = &self.end.requests;
        if requests.is_modern() {
            // The modern era has no requests from server to client, and a
            // modern client writes no responses.
            let method = &request.request.method;
            warn!("Ignoring the request {method} of a modern server");
            return;
        }
        // Track the request before the next read, so that a cancellation
        // reaches it before its task starts.
        let context = self.context.begin_request(&request.id, &self.end.closed);
        serve_request(
            Arc::clone(&self.handler),
            context,
            request,
            requests.clone(),
        );
    }

    /// Handle one message of the server.
    async fn receive(&self, mut incoming: IncomingMessage) {
        let requests = &self.end.requests;
        let failure = incoming.extensions.remove::<Error>();
        debug!("Received {}", incoming.message.summary());
        match incoming.message {
            JSONRPCMessage::Response(response) => match failure {
                Some(error) => requests.handle_failure(&response, error),
                None => requests.handle_response(response).await,
            },
            JSONRPCMessage::Notification(notification) => {
                if let Err(err) = self.receive_notification(notification).await {
                    error!("Failed to handle server notification: {}", err);
                }
            }
            JSONRPCMessage::Request(request) => self.serve(request),
        }
    }

    /// Pass a notification to the subscriptions, to the request that it
    /// cancels, and to the handler.
    async fn receive_notification(&self, notification: JSONRPCNotification) -> Result<()> {
        let meta = notification
            .notification
            .params
            .as_ref()
            .and_then(|params| params._meta.clone());
        let typed = parse_typed_notification::<ServerNotification>(notification.notification)?;
        self.end.subscriptions.deliver(&typed, meta.as_ref());
        if matches!(typed, ServerNotification::SubscriptionsAcknowledged { .. }) {
            // It answers the client, and reports nothing to the handler.
            return Ok(());
        }
        if let ServerNotification::Cancelled {
            request_id: Some(request_id),
            ..
        } = &typed
        {
            // A modern server ends a subscription, which is a request of the
            // client. A legacy server cancels a request of its own.
            if self.end.requests.is_modern() {
                self.end.requests.handle_cancelled(request_id);
            } else {
                self.context.mark_cancelled(request_id);
            }
        }
        self.handler.notification(&self.context, typed).await
    }
}

/// Write the notifications of the client and the notices about abandoned
/// requests, until the connection ends. A failed write ends the connection.
async fn write_messages(
    sink: TransportSink,
    closed: CancellationToken,
    mut notifications: mpsc::Receiver<ClientNotification>,
    mut cancellations: mpsc::UnboundedReceiver<RequestId>,
) {
    let write = async {
        loop {
            let notification = tokio::select! {
                Some(notification) = notifications.recv() => notification,
                // Tell the server about each request that the client stopped
                // waiting for, including one whose deadline passed.
                Some(request_id) = cancellations.recv() => ClientNotification::cancelled(
                    Some(request_id),
                    Some("the client stopped waiting for the response".to_owned()),
                ),
                else => return,
            };
            let message = JSONRPCMessage::Notification(create_jsonrpc_notification(&notification));
            if let Err(e) = sink.lock().await.send(message).await {
                error!("Error sending notification to server: {}", e);
                closed.cancel();
                return;
            }
        }
    };
    tokio::select! {
        // At the end, what waits in the queues still goes to a server that
        // reads: it learns which requests nobody waits for.
        biased;
        () = write => {}
        () = closed.cancelled() => {}
    }
}
