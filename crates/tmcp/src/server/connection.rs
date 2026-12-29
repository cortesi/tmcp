//! One connection of a server to one client over a transport.
//!
//! The connection task reads the messages of the client and never waits for a
//! handler or for the transport to write: each request runs on a task of its
//! own in the set of the connection, the callbacks of notifications run in
//! order on one task, and one writer task owns the write half.
//!
//! The connection ends when the client closes its side, the transport fails,
//! or the server stops. Handlers then see `connection_closed`, their asks for
//! client input fail, and the subscriptions close. The connection delivers the
//! responses of the running handlers before it calls `on_shutdown`. After a
//! stop, handlers get a grace period, and are then aborted.

use std::{
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use futures::{
    FutureExt, Sink, SinkExt, Stream, StreamExt,
    stream::{SplitSink, SplitStream},
};
use http::Extensions;
use tokio::{
    sync::{Mutex as AsyncMutex, OnceCell, mpsc},
    task::{JoinHandle, JoinSet},
    time::sleep,
};
use tokio_util::sync::{CancellationToken, DropGuard, PollSender};
use tracing::{debug, error, info, warn};

use super::{
    Server,
    dispatch::{Audience, Shared, caught, dispatch},
    scope::Outlet,
};
use crate::{
    Error, Result, ServerCtx, ServerHandler,
    context::{ClientPeer, InFlight},
    era::{self, RequestContext, Routed},
    jsonrpc::{
        error_response, jsonrpc_response_in, notification_message, parse_typed_notification,
        parse_typed_request,
    },
    legacy::{
        session::{self, LegacySession},
        stream::{RequestStream, withdrawal},
    },
    request_handler::{CancelSender, RequestHandler},
    schema::{
        ClientNotification, ClientRequest, Era, JSONRPCMessage, JSONRPCNotification,
        JSONRPCRequest, JSONRPCResponse, Request, RequestId, legacy::InitializeResult,
    },
    transport::{IncomingMessage, Transport, TransportStream},
};

/// The most messages that wait for the writer. A handler that sends a
/// response waits for room, and a notification without room fails.
const WRITE_QUEUE: usize = 64;

/// How long the handlers and the writer of a stopped server may go on.
pub const STOP_GRACE: Duration = Duration::from_secs(2);

/// The transport of a connection.
type Wire = Box<dyn TransportStream>;

/// What the tasks of a connection share.
struct Core {
    /// The handler of the connection.
    handler: Arc<dyn ServerHandler>,
    /// The dispatch state.
    shared: Arc<Shared>,
    /// The connection context, from which each request derives its own.
    ctx: ServerCtx,
    /// The requests of the server to a legacy client.
    requests: RequestHandler,
    /// The messages for the client.
    queue: mpsc::Sender<JSONRPCMessage>,
    /// The requests of the client that have no response yet.
    in_flight: InFlight,
    /// The address of the client.
    remote_addr: String,
    /// Whether `on_connect` succeeded, once it has run.
    connected: OnceCell<bool>,
    /// Cancelled when `on_connect` refuses the client.
    refused: CancellationToken,
    /// The context of the first modern request, for the callbacks that belong
    /// to no request.
    modern: OnceLock<RequestContext>,
}

impl Core {
    /// Queue `response`, unless the client cancelled the request `id`.
    async fn respond(&self, id: &RequestId, response: JSONRPCResponse) {
        if self.in_flight.finish(id) {
            debug!("Server suppressing response for cancelled request: {id:?}");
            return;
        }
        let message = JSONRPCMessage::Response(response);
        debug!("Server sending {}", message.summary());
        self.send(message).await;
    }

    /// Queue `message` for the writer.
    async fn send(&self, message: JSONRPCMessage) {
        if self.queue.send(message).await.is_err() {
            debug!("The connection ended before a message was sent");
        }
    }

    /// Serve one request, after the handshake that came before it.
    async fn serve(
        self: Arc<Self>,
        request: JSONRPCRequest,
        mut extensions: Extensions,
        cancel: CancellationToken,
        handshakes: Handshakes,
    ) {
        handshakes.wait().await;
        let id = request.id.clone();
        debug!(
            "Server handling request: {id:?} method: {}",
            request.request.method
        );
        let stream = extensions.remove::<RequestStream>();
        let mut ctx = self
            .ctx
            .with_extensions(extensions)
            .for_request(id.clone(), cancel);
        if let Some(stream) = stream {
            ctx = ctx.with_request_stream(stream);
        }
        let session = self.shared.legacy.session.get();
        let context = session.map(LegacySession::request_context);
        let response = match era::route(&request, context, &self.shared.versions) {
            Ok(Routed::Initialize) => {
                let result = caught(self.initialize(&ctx, request.request)).await;
                jsonrpc_response_in(Era::Legacy, id.clone(), result)
            }
            Ok(Routed::Request(context)) => {
                let era = context.era();
                if era == Era::Modern {
                    self.modern.get_or_init(|| RequestContext {
                        log_level: None,
                        ..(*context).clone()
                    });
                }
                let ctx = ctx.with_request_context(*context);
                let result = caught(async {
                    self.connect(&ctx).await?;
                    let handler = self.handler.as_ref();
                    dispatch(handler, Some(&self.handler), &ctx, request.request).await
                });
                jsonrpc_response_in(era, id.clone(), result.await)
            }
            Err(error) => error_response(id.clone(), error),
        };
        self.respond(&id, response).await;
    }

    /// Run the legacy handshake, and return the result of the `initialize`
    /// request.
    async fn initialize(&self, ctx: &ServerCtx, request: Request) -> Result<InitializeResult> {
        let state = &self.shared.legacy.session;
        let repeated =
            || Error::InvalidRequest("initialize may only be sent once per connection".to_owned());
        if state.get().is_some() {
            return Err(repeated());
        }
        let ClientRequest::Initialize {
            protocol_version,
            capabilities,
            client_info,
            ..
        } = parse_typed_request("initialize", request.params)?
        else {
            return Err(Error::MethodNotFound(request.method));
        };
        let mut session = LegacySession::negotiate(
            &self.shared.versions,
            &protocol_version,
            *capabilities,
            client_info,
        )?;
        let ctx = ctx.with_request_context(session.request_context());
        self.connect(&ctx).await?;
        let result = session.describe(self.handler.as_ref(), &ctx).await?;
        state.set(session).map_err(|_| repeated())?;
        Ok(result)
    }

    /// Run `on_connect` before the first request of the connection. Its error
    /// answers the request of `ctx`, and ends the connection.
    async fn connect(&self, ctx: &ServerCtx) -> Result<()> {
        let mut refusal = Error::ConnectionClosed;
        let connected = self
            .connected
            .get_or_init(|| async {
                // The handler can keep the context, whose request then ends.
                let ctx = &ctx.for_dispatch(None);
                let _closing = ctx.scope.close_on_drop();
                match caught(self.handler.on_connect(ctx, &self.remote_addr)).await {
                    Ok(()) => true,
                    Err(error) => {
                        error!("Error during on_connect: {error}");
                        refusal = error;
                        self.refused.cancel();
                        false
                    }
                }
            })
            .await;
        if *connected { Ok(()) } else { Err(refusal) }
    }

    /// Tell the handler that the client follows nothing more, and that it is
    /// done.
    async fn shut_down(&self) {
        let handler = self.handler.as_ref();
        let ctx = self.callback_ctx(Extensions::new());
        if let Err(error) = caught(session::unfollow_all(handler, &ctx, &self.shared)).await {
            error!("Error handling the end of the resource subscriptions: {error}");
        }
        if let Err(error) = caught(handler.on_shutdown()).await {
            error!("Error during server shutdown: {error}");
        }
    }

    /// Return the context of a callback that belongs to no request.
    fn callback_ctx(&self, extensions: Extensions) -> ServerCtx {
        let ctx = self.ctx.with_extensions(extensions);
        let session = self.shared.legacy.session.get();
        match session
            .map(LegacySession::request_context)
            .or_else(|| self.modern.get().cloned())
        {
            Some(context) => ctx.with_request_context(context),
            None => ctx,
        }
    }
}

/// The handshake that the requests of a connection wait for. A client may
/// send requests before it reads the result of its `initialize` request.
#[derive(Clone, Default)]
struct Handshakes(Option<CancellationToken>);

impl Handshakes {
    /// Return the wait of an `initialize` request, and make the messages
    /// after it wait until the guard drops.
    fn enter(&mut self) -> (Self, DropGuard) {
        let done = CancellationToken::new();
        let earlier = Self(self.0.replace(done.clone()));
        (earlier, done.drop_guard())
    }

    /// Wait until the handshake is over.
    async fn wait(&self) {
        if let Some(done) = &self.0 {
            done.cancelled().await;
        }
    }
}

/// A notification of the client on its way to the handler.
struct Callback {
    /// The notification.
    notification: ClientNotification,
    /// The transport extensions of its message.
    extensions: Extensions,
    /// The handshake that comes before it.
    handshakes: Handshakes,
}

/// Give the notifications of the client to the handler, in order.
async fn run_callbacks(core: Arc<Core>, mut callbacks: mpsc::UnboundedReceiver<Callback>) {
    while let Some(callback) = callbacks.recv().await {
        callback.handshakes.wait().await;
        let ctx = core.callback_ctx(callback.extensions);
        let handled = core.handler.notification(&ctx, callback.notification);
        if let Err(error) = caught(handled).await {
            error!("Error handling notification: {error}");
        }
    }
}

/// The write half of a connection, which one task owns.
struct Writer {
    /// The task.
    task: JoinHandle<()>,
    /// Tells the task to write what is queued, and to end. The queue has
    /// senders in contexts that handlers keep, so it cannot tell the end.
    finish: CancellationToken,
    /// Cancelled when the task has ended.
    ended: CancellationToken,
}

impl Writer {
    /// Start the writer of `sink`, with the state of the connection, the
    /// requests of the server, the queue of its messages, and the queue of the
    /// IDs of abandoned requests.
    fn start(
        sink: SplitSink<Wire, JSONRPCMessage>,
        shared: Arc<Shared>,
        requests: RequestHandler,
        queue: mpsc::Receiver<JSONRPCMessage>,
        abandoned: mpsc::UnboundedReceiver<RequestId>,
    ) -> Self {
        let finish = CancellationToken::new();
        let ended = CancellationToken::new();
        let guard = ended.clone().drop_guard();
        let task = tokio::spawn({
            let finish = finish.clone();
            async move {
                if let Err(error) = write(sink, &shared, requests, queue, abandoned, finish).await {
                    error!("Error sending message to client: {error}");
                }
                drop(guard);
            }
        });
        Self {
            task,
            finish,
            ended,
        }
    }
}

/// Send `message`, and flush it: the split sink reports a refusal only then.
///
/// A message that the transport refuses, because it is too large, fails alone
/// and not the connection: an error response replaces a response, and an error
/// answers a request of the server, which `requests` tracks. A notification is
/// dropped, and a request whose ID leaves no room for an error response gets no
/// answer.
async fn send(
    sink: &mut SplitSink<Wire, JSONRPCMessage>,
    requests: &RequestHandler,
    message: JSONRPCMessage,
) -> Result<()> {
    let refusal = match &message {
        JSONRPCMessage::Response(response) => {
            RequestHandler::response_id(response).map(|id| (id, true))
        }
        JSONRPCMessage::Request(request) => Some((request.id.clone(), false)),
        _ => None,
    };
    let error = match sink.send(message).await {
        Err(error @ Error::InvalidMessageFormat { .. }) => error,
        outcome => return outcome,
    };
    error!("A message was not sent: {error}");
    let Some((id, is_response)) = refusal else {
        return Ok(());
    };
    let response = error_response(id, error);
    if is_response {
        return match sink.send(JSONRPCMessage::Response(response)).await {
            Err(error @ Error::InvalidMessageFormat { .. }) => {
                error!("An error response was not sent: {error}");
                Ok(())
            }
            outcome => outcome,
        };
    }
    requests.handle_response(response).await;
    Ok(())
}

/// Write the queued messages until `finish`, and then those that are left. Each
/// one goes through [`send`], so only a failure of the transport ends the
/// writer, and with it the connection.
async fn write(
    mut sink: SplitSink<Wire, JSONRPCMessage>,
    shared: &Shared,
    requests: RequestHandler,
    mut queue: mpsc::Receiver<JSONRPCMessage>,
    mut abandoned: mpsc::UnboundedReceiver<RequestId>,
    finish: CancellationToken,
) -> Result<()> {
    let deferred = &shared.legacy.deferred;
    loop {
        tokio::select! {
            biased;
            Some(id) = abandoned.recv() => {
                // The request goes out before its cancellation.
                while let Ok(message) = queue.try_recv() {
                    send(&mut sink, &requests, message).await?;
                }
                send(&mut sink, &requests, withdrawal(id)).await?;
            }
            change = deferred.next() => {
                send(&mut sink, &requests, notification_message(&change)).await?;
            }
            Some(message) = queue.recv() => send(&mut sink, &requests, message).await?,
            () = finish.cancelled() => break,
        }
    }
    queue.close();
    while let Some(message) = queue.recv().await {
        send(&mut sink, &requests, message).await?;
    }
    while let Some(change) = deferred.pop() {
        send(&mut sink, &requests, notification_message(&change)).await?;
    }
    sink.close().await
}

/// The sending side of the write queue, as the transport of the requests of
/// the server.
struct QueueTransport(PollSender<JSONRPCMessage>);

impl Stream for QueueTransport {
    type Item = Result<IncomingMessage>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }
}

impl Sink<JSONRPCMessage> for QueueTransport {
    type Error = Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.0
            .poll_ready_unpin(cx)
            .map_err(|_| Error::ConnectionClosed)
    }

    fn start_send(mut self: Pin<&mut Self>, message: JSONRPCMessage) -> Result<()> {
        self.0
            .start_send_unpin(message)
            .map_err(|_| Error::ConnectionClosed)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl TransportStream for QueueTransport {}

/// Return the handler of the requests of the server to its client, which go
/// through `queue`.
fn outbound_requests(
    queue: mpsc::Sender<JSONRPCMessage>,
    abandoned: CancelSender,
) -> RequestHandler {
    let transport: Wire = Box::new(QueueTransport(PollSender::new(queue)));
    let (sink, _) = transport.split();
    let requests = RequestHandler::new(Some(Arc::new(AsyncMutex::new(sink))), "srv-req".to_owned());
    requests.set_cancellations(Some(abandoned));
    requests
}

/// A connection that reads the messages of its client.
pub struct Connection {
    /// What the tasks of the connection share.
    core: Arc<Core>,
    /// The read half of the transport.
    incoming: SplitStream<Wire>,
    /// The write half of the transport.
    writer: Writer,
    /// The task of each request.
    tasks: JoinSet<()>,
    /// The notifications for the handler.
    callbacks: mpsc::UnboundedSender<Callback>,
    /// The task that gives the notifications to the handler.
    callback_task: JoinHandle<()>,
    /// The last handshake.
    handshakes: Handshakes,
}

impl Connection {
    /// Open a connection of `server` over `transport`.
    pub async fn open(server: &Server, mut transport: Box<dyn Transport>) -> Result<Self> {
        transport.connect().await?;
        let remote_addr = transport.remote_addr();
        let (sink, incoming) = transport.framed()?.split();
        let (queue, queued) = mpsc::channel(WRITE_QUEUE);
        let (abandoned_tx, abandoned) = mpsc::unbounded_channel();
        let requests = outbound_requests(queue.clone(), abandoned_tx);
        let outlet = Outlet::Connection(queue.clone());
        let shared = Shared::new(server, Audience::Connection(outlet.clone()));
        let writer = Writer::start(
            sink,
            Arc::clone(&shared),
            requests.clone(),
            queued,
            abandoned,
        );
        let peer = ClientPeer::Remote {
            requests: requests.clone(),
        };
        let core = Arc::new(Core {
            handler: server.create_handler(),
            ctx: ServerCtx::new(Arc::clone(&shared), peer, outlet),
            shared,
            requests,
            queue,
            in_flight: InFlight::default(),
            remote_addr,
            connected: OnceCell::new(),
            refused: CancellationToken::new(),
            modern: OnceLock::new(),
        });
        let (callbacks, received) = mpsc::unbounded_channel();
        let callback_task = tokio::spawn(run_callbacks(Arc::clone(&core), received));
        Ok(Self {
            core,
            incoming,
            writer,
            tasks: JoinSet::new(),
            callbacks,
            callback_task,
            handshakes: Handshakes::default(),
        })
    }

    /// Return the dispatch state of the connection.
    pub fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.core.shared)
    }

    /// Serve the client until it goes, or until `stop`.
    pub async fn run(mut self, stop: CancellationToken) {
        info!("MCP server started");
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                () = self.core.refused.cancelled() => break,
                () = self.writer.ended.cancelled() => break,
                Some(_) = self.tasks.join_next() => {}
                incoming = self.incoming.next() => {
                    if !self.receive(incoming).await {
                        break;
                    }
                }
            }
        }
        self.finish(stop).await;
        info!("MCP server stopped");
    }

    /// Take what the transport read, and return whether the client can send
    /// more.
    async fn receive(&mut self, incoming: Option<Result<IncomingMessage>>) -> bool {
        match incoming {
            Some(Ok(incoming)) => self.take(incoming).await,
            // Answer a malformed request and keep the connection.
            Some(Err(Error::MalformedMessage(malformed))) => {
                warn!("Malformed JSON-RPC message: {malformed}");
                if let Some(response) = malformed.response {
                    self.send(JSONRPCResponse::Error(*response));
                }
            }
            Some(Err(error)) => {
                error!("Error reading message: {error}");
                return false;
            }
            None => {
                info!("Client disconnected");
                return false;
            }
        }
        true
    }

    /// Send a response on a task of its own, so that the connection goes on
    /// reading while the queue is full.
    fn send(&mut self, response: JSONRPCResponse) {
        let core = Arc::clone(&self.core);
        self.tasks
            .spawn(async move { core.send(JSONRPCMessage::Response(response)).await });
    }

    /// Take one message of the client.
    async fn take(&mut self, incoming: IncomingMessage) {
        let extensions = incoming.extensions;
        match incoming.message {
            JSONRPCMessage::Request(request) => self.start_request(request, extensions),
            JSONRPCMessage::Response(response) => {
                self.core.requests.handle_response(response).await;
            }
            JSONRPCMessage::Notification(notification) => {
                self.take_notification(notification, extensions);
            }
        }
    }

    /// Start the task of a request.
    fn start_request(&mut self, request: JSONRPCRequest, extensions: Extensions) {
        let core = Arc::clone(&self.core);
        // The request is in flight before the next message is read, which can
        // cancel it.
        let Some(cancel) = core.in_flight.begin(&request.id) else {
            let error = Error::InvalidRequest("a request with this ID is in progress".to_owned());
            self.send(error_response(request.id, error));
            return;
        };
        if request.request.method == "initialize" {
            let (earlier, done) = self.handshakes.enter();
            self.tasks.spawn(async move {
                core.serve(request, extensions, cancel, earlier).await;
                drop(done);
            });
        } else {
            let handshakes = self.handshakes.clone();
            self.tasks
                .spawn(core.serve(request, extensions, cancel, handshakes));
        }
    }

    /// Take a notification: cancel the request that it cancels, and pass it
    /// to the handler.
    fn take_notification(&self, notification: JSONRPCNotification, extensions: Extensions) {
        debug!(
            "Received notification: {}",
            notification.notification.method
        );
        let notification =
            match parse_typed_notification::<ClientNotification>(notification.notification) {
                Ok(notification) => notification,
                Err(error) => {
                    warn!("Failed to deserialize client notification: {error}");
                    return;
                }
            };
        if let ClientNotification::Cancelled {
            request_id: Some(request_id),
            ..
        } = &notification
        {
            self.core.in_flight.cancel(request_id);
        }
        let callback = Callback {
            notification,
            extensions,
            handshakes: self.handshakes.clone(),
        };
        if self.callbacks.send(callback).is_err() {
            debug!("The callbacks of the connection have ended");
        }
    }

    /// End the connection, whose client sends nothing more or whose server
    /// stops.
    async fn finish(self, stop: CancellationToken) {
        let Self {
            core,
            writer,
            mut tasks,
            callbacks,
            mut callback_task,
            ..
        } = self;
        let shared = &core.shared;
        shared.closed.cancel();
        core.requests.shutdown();
        shared.held.close();
        drop(callbacks);
        let overdue = async move {
            stop.cancelled().await;
            sleep(STOP_GRACE).await;
        }
        .shared();
        let handlers = async {
            while tasks.join_next().await.is_some() {}
            shared.held.drain().await;
            if (&mut callback_task).await.is_err() {
                error!("The callbacks of the connection failed");
            }
        };
        tokio::select! {
            () = handlers => {}
            () = overdue.clone() => warn!("Aborting the handlers of a stopped server"),
        }
        tasks.abort_all();
        shared.held.abort();
        callback_task.abort();
        core.shut_down().await;

        writer.finish.cancel();
        let mut task = writer.task;
        tokio::select! {
            _ = &mut task => {}
            () = overdue => task.abort(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tokio::time::timeout;

    use super::*;
    use crate::{
        Arguments, ServerHandle,
        schema::{
            CallToolResponse, CallToolResult, LoggingLevel, ServerDescription, ServerNotification,
        },
        transport::TestTransport,
    };

    /// The frame limit of the transport of the tests.
    const LIMIT: usize = 4096;

    /// The resource that the legacy client of the tests follows.
    const FOLLOWED: &str = "file:///dir";

    /// A server whose tools `result` and `error` answer with too much, and
    /// whose tools `update` and `deferred` send an update that is too large,
    /// and one that is not.
    struct Verbose;

    #[async_trait]
    impl ServerHandler for Verbose {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("verbose")
                .with_tools()
                .with_logging()
                .with_resources_subscribe())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            if name == "deferred" {
                // The tool does not yield, so the queue of the writer fills,
                // and the updates wait outside it.
                let mut logs = 0..=WRITE_QUEUE;
                assert!(logs.any(|log| ctx.send_log(LoggingLevel::Error, log).is_err()));
            }
            if name == "deferred" || name == "update" {
                for below in ["x".repeat(LIMIT), name.clone()] {
                    let uri = format!("{FOLLOWED}/{below}");
                    ctx.notify(ServerNotification::resource_updated(uri))?;
                }
            }
            let text = match name.as_str() {
                "result" => "x".repeat(LIMIT),
                "error" => return Err(Error::InternalError("x".repeat(LIMIT))),
                _ => name,
            };
            Ok(CallToolResult::new().with_text_content(text).into())
        }
    }

    /// Serve [`Verbose`] over a transport with [`LIMIT`], and return the
    /// server and the stream of its client.
    async fn serve() -> (ServerHandle, Wire) {
        let (client, server) = TestTransport::create_pair_with_limit(LIMIT);
        let server = ServerHandle::from_transport(Server::new(|| Verbose), server)
            .await
            .expect("serve");
        (server, client.framed().expect("a stream"))
    }

    /// Send `message` to the server.
    async fn send_json(client: &mut Wire, message: Value) {
        let message = serde_json::from_value(message).expect("a message");
        client.send(message).await.expect("send");
    }

    /// Return the next message of the server.
    async fn next(client: &mut Wire) -> Value {
        let incoming = timeout(Duration::from_secs(5), client.next())
            .await
            .expect("a message in time")
            .expect("an open connection")
            .expect("a message");
        serde_json::to_value(incoming.message).expect("JSON")
    }

    /// Call the tool `name`, and return the next message of the server.
    async fn call(client: &mut Wire, id: i64, name: &str) -> Value {
        let call = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }}
        });
        send_json(client, call).await;
        next(client).await
    }

    #[tokio::test]
    async fn an_error_replaces_a_response_over_the_frame_limit() {
        let (_server, mut client) = serve().await;
        for (id, name) in [(1, "result"), (2, "error")] {
            let refused = call(&mut client, id, name).await;
            assert_eq!(refused["id"], id, "{refused}");
            assert_eq!(refused["error"]["code"], -32603, "{refused}");
        }
        let small = call(&mut client, 3, "small").await;
        assert_eq!(small["result"]["content"][0]["text"], "small", "{small}");
    }

    #[tokio::test]
    async fn an_id_that_fits_in_no_response_does_not_end_the_connection() {
        let (_server, mut client) = serve().await;
        // The request fits in a frame, and an error response with its ID does
        // not.
        let id = "x".repeat(LIMIT - 64);
        send_json(
            &mut client,
            json!({"jsonrpc": "2.0", "id": id, "method": "x"}),
        )
        .await;
        // The second call shows that the first one did not overtake the
        // refusal.
        for id in [1, 2] {
            let small = call(&mut client, id, "small").await;
            assert_eq!(small["id"], id, "{small}");
            assert_eq!(small["result"]["content"][0]["text"], "small", "{small}");
        }
    }

    /// Return a legacy request.
    fn request(id: i64, method: &str, params: &Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    #[tokio::test]
    async fn an_update_over_the_frame_limit_is_dropped_alone() {
        let (_server, mut client) = serve().await;
        let initialize = json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "client", "version": "1"}
        });
        for (id, method, params) in [
            (0, "initialize", initialize),
            (1, "resources/subscribe", json!({"uri": FOLLOWED})),
        ] {
            send_json(&mut client, request(id, method, &params)).await;
            let done = next(&mut client).await;
            assert!(done["id"] == id && done["result"].is_object(), "{done}");
        }
        for (id, name) in [(2, "update"), (3, "deferred"), (4, "small")] {
            let call = request(id, "tools/call", &json!({"name": name}));
            send_json(&mut client, call).await;
            let mut updates = Vec::new();
            let done = loop {
                let message = next(&mut client).await;
                match message["method"].as_str() {
                    Some("notifications/resources/updated") => {
                        updates.push(message["params"]["uri"].clone());
                    }
                    Some(_) => {}
                    None => break message,
                }
            };
            assert_eq!(done["result"]["content"][0]["text"], name, "{done}");
            let small = (name != "small").then(|| json!(format!("{FOLLOWED}/{name}")));
            assert_eq!(updates, Vec::from_iter(small));
        }
    }

    #[tokio::test]
    async fn the_last_changes_go_out_around_one_over_the_frame_limit() {
        let (server, client) = TestTransport::create_pair_with_limit(LIMIT);
        let mut client = client.framed().expect("a stream");
        // The read half stays, so only the writer can close the transport.
        let (sink, _incoming) = server.framed().expect("a stream").split();
        let (queue, queued) = mpsc::channel(1);
        let (abandoned_tx, abandoned) = mpsc::unbounded_channel();
        let requests = outbound_requests(queue.clone(), abandoned_tx);
        let outlet = Outlet::Connection(queue.clone());
        let shared = Shared::new(&Server::new(|| Verbose), Audience::Connection(outlet));
        let finish = CancellationToken::new();
        finish.cancel();

        // The writer has left its loop, and waits for the last sender of the
        // queue, when the changes come.
        let room = queue.reserve().await.expect("room");
        let mut write = pin!(write(sink, &shared, requests, queued, abandoned, finish));
        assert!(write.as_mut().now_or_never().is_none());
        assert!(queue.is_closed());
        for uri in ["first", &"x".repeat(LIMIT), "last"] {
            let change = ServerNotification::resource_updated(uri);
            shared.legacy.defer(change);
        }
        drop(room);
        write.await.expect("the writer closes the transport");

        for uri in ["first", "last"] {
            let change = next(&mut client).await;
            assert_eq!(change["params"]["uri"], uri, "{change}");
        }
        let end = timeout(Duration::from_secs(5), client.next()).await;
        let end = end.expect("the writer closes the transport in time");
        assert!(end.is_none(), "the transport is open");
    }
}
