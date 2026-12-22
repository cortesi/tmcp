//! The client: configuration, connections, and the operations of a server.

/// Tool calls, and requests with rounds of client input.
mod call;
/// Connecting to a server, and choosing the era of the connection.
mod connect;
/// The tasks that read and write the transport.
mod connection;
/// Answers to what a server asks for.
mod input;
/// Subscriptions to change notifications.
mod subscription;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};

pub use self::{
    call::ToolCall,
    connect::SpawnedServer,
    subscription::{Subscription, SubscriptionRegistry},
};
use self::{connect::Established, connection::Connection};
use crate::{
    Arguments, Error, Result,
    connection::ClientHandler,
    custom::{CustomRequest, check_payload},
    legacy::client::LegacyClient,
    request_handler::{PendingRequest, RequestHandler, timeout_millis},
    schema::*,
};

/// The most rounds of client input that one request runs, unless the client
/// sets another limit.
const DEFAULT_INPUT_ROUNDS: usize = 32;

/// Default no-op implementation of ClientHandler for unit type
#[async_trait]
impl ClientHandler for () {
    // All methods use default implementations
}

/// A client of one MCP server.
///
/// Configure it with the `with_` methods, and connect it with one of the
/// `connect_` methods. Its methods then take `&self`, so an `Arc<Client>` can
/// serve many tasks at once.
///
/// ```ignore
/// let mut client = Client::new("my-client", "1.0.0");
/// client.connect_tcp("127.0.0.1:3000").await?;
/// let result = client.call_tool("echo", EchoArgs { message }).await?;
/// ```
pub struct Client<C: ClientHandler = ()> {
    /// Tracks requests and routes responses.
    requests: RequestHandler,
    /// Answers the server, and receives its notifications.
    handler: Arc<C>,
    /// The name and version of the client software.
    info: Implementation,
    /// Capabilities advertised to the server.
    capabilities: ClientCapabilities,
    /// MCP protocol versions in client preference order.
    protocol_versions: SupportedProtocolVersions,
    /// How long the `server/discover` probe of `init` waits for an answer,
    /// when the caller set a time.
    discovery_timeout: Option<Duration>,
    /// The most rounds of client input that one request runs.
    input_rounds: usize,
    /// The connection to the server.
    connection: Option<Connection>,
}

impl Client<()> {
    /// Create a new MCP client with default configuration.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            requests: RequestHandler::new(None, "req".to_string()),
            handler: Arc::new(()),
            info: Implementation::new(name, version),
            capabilities: ClientCapabilities::default(),
            protocol_versions: SupportedProtocolVersions::default(),
            discovery_timeout: None,
            input_rounds: DEFAULT_INPUT_ROUNDS,
            connection: None,
        }
    }

    /// Answer the server with `handler`.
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
            requests: self.requests,
            handler: Arc::new(handler),
            info: self.info,
            capabilities: self.capabilities,
            protocol_versions: self.protocol_versions,
            discovery_timeout: self.discovery_timeout,
            input_rounds: self.input_rounds,
            connection: self.connection,
        }
    }
}

impl<C: ClientHandler + 'static> Client<C> {
    /// Set the client capabilities.
    pub fn with_capabilities(mut self, capabilities: ClientCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Replace the MCP protocol versions offered by this client.
    pub fn with_protocol_versions(mut self, versions: SupportedProtocolVersions) -> Self {
        self.protocol_versions = versions;
        self
    }

    /// Set the default request timeout for this connection. A change after
    /// the connect applies to later requests.
    ///
    /// The deadline of a request starts before its send, so a blocked
    /// transport counts toward it. A zero duration disables the deadline. See
    /// [`Self::without_request_timeout`].
    pub fn with_request_timeout(self, timeout: Duration) -> Self {
        self.requests.set_timeout(timeout_millis(timeout));
        self
    }

    /// Wait for every response without a deadline.
    ///
    /// Use this for a peer whose tools can block on a human decision, or for a
    /// handshake with a server that builds before it answers. Transport
    /// shutdown and cancellation still complete a pending request.
    pub fn without_request_timeout(self) -> Self {
        self.requests.set_timeout(0);
        self
    }

    /// Set how long the client waits for the answer to its `server/discover`
    /// probe before it treats the server as legacy. A zero duration waits
    /// without a deadline.
    ///
    /// Without it, [`Self::connect_process`] and [`Self::connect_child`] wait
    /// for the request timeout of the client, because a command can take long
    /// to start, or 60 seconds when it has none. Every other connection waits 10 seconds, or the request
    /// timeout when that is shorter. A client without a legacy version has no
    /// fallback, and always waits for the request timeout.
    pub fn with_discovery_timeout(mut self, timeout: Duration) -> Self {
        self.discovery_timeout = Some(timeout);
        self
    }

    /// Set how many rounds of client input one request may run. The default is
    /// 32.
    ///
    /// A request that asks again after the last round fails, and the client
    /// handler does not see what it asks for. The rounds of a task count in the
    /// same way. Zero refuses every request for input on a modern connection.
    pub fn with_input_rounds(mut self, rounds: usize) -> Self {
        self.input_rounds = rounds;
        self
    }

    /// Return the outcome of [`Self::init`].
    fn established(&self) -> Option<&Established> {
        self.connection.as_ref()?.established.as_ref()
    }

    /// Return the operations of a legacy connection, or `None` on a modern
    /// one.
    fn legacy(&self) -> Option<LegacyClient<'_>> {
        (!self.requests.is_modern()).then_some(LegacyClient {
            requests: &self.requests,
        })
    }

    /// Return the description of the server, after [`Self::init`].
    pub fn server(&self) -> Option<&ServerDescription> {
        self.established().map(|established| &established.server)
    }

    /// Return the protocol version of the connection, after [`Self::init`].
    pub fn protocol_version(&self) -> Option<&ProtocolVersion> {
        self.established().map(|established| &established.version)
    }

    /// Return the protocol versions that the server supports, after
    /// [`Self::init`]. A legacy server names only the version of the
    /// connection. Before `init` there are none.
    pub fn supported_versions(&self) -> &[ProtocolVersion] {
        self.established()
            .map_or(&[], |established| &established.supported)
    }

    /// Return the era of the connection, after [`Self::init`].
    pub fn era(&self) -> Option<Era> {
        self.protocol_version().map(ProtocolVersion::era)
    }

    /// Returns whether this client has an active transport.
    ///
    /// This method does not send a request. It becomes false when the peer
    /// closes the transport or after [`Self::disconnect`] starts.
    pub fn is_connected(&self) -> bool {
        self.requests.is_connected()
    }

    /// Send any standard request, and return the future of its response as
    /// soon as it is sent.
    ///
    /// Use it to send a request now and await it later, or to know its ID. The
    /// methods of the client, such as [`Self::call_tool`], are the better way
    /// to get a result: this request runs one round only. A server that asks
    /// for client input ends it with [`Error::InputRequired`], and a tool call
    /// that a server answers with a task decodes only as a
    /// [`CallToolResponse`].
    ///
    /// `timeout` is the deadline of the request, which includes its send. A
    /// zero duration disables it, and `None` takes the default of the client.
    /// A request past its deadline is cancelled, and fails with
    /// [`Error::Timeout`].
    ///
    /// ```ignore
    /// let limit = Duration::from_secs(5);
    /// let pending = client
    ///     .request::<ListToolsResult>(ClientRequest::list_tools(None), limit)
    ///     .await?;
    /// let id = pending.id().clone();
    /// let tools = pending.await?;
    /// ```
    pub async fn request<T: DeserializeOwned>(
        &self,
        request: ClientRequest,
        timeout: impl Into<Option<Duration>> + Send,
    ) -> Result<PendingRequest<T>> {
        self.requests
            .prepare(&request, timeout.into())?
            .send()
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
        let response = self
            .requests
            .prepare_raw(body, timeout_override)
            .send()
            .await?
            .await?;
        if let JSONRPCResponse::Result(result) = &response {
            check_payload(&method, &result.result, payload_limit)?;
        }
        RequestHandler::decode_response(&method, false, response)
    }

    /// Send a request that asks for no client input, and wait for its result.
    async fn request_once<T: DeserializeOwned>(&self, request: ClientRequest) -> Result<T> {
        self.requests.request(&request, None).await
    }

    /// Check that the server answers.
    ///
    /// A legacy connection sends `ping`. The modern era has no ping, so a
    /// modern connection sends `server/discover`, which every modern server
    /// answers.
    pub async fn ping(&self) -> Result<()> {
        if let Some(legacy) = self.legacy() {
            return legacy.ping().await;
        }
        let _: DiscoverResult = self.request_once(ClientRequest::discover()).await?;
        Ok(())
    }

    /// List available tools with optional pagination
    pub async fn list_tools(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListToolsResult> {
        self.request_once(ClientRequest::list_tools(cursor.into()))
            .await
    }

    /// Call the tool `name`. Await the call for its result.
    ///
    /// `arguments` is any value that serializes to a JSON object: a struct, a
    /// map, or [`Arguments`]. Pass `()` to a tool without parameters. A value
    /// that does not serialize fails the call when it is awaited.
    ///
    /// ```ignore
    /// let result = client.call_tool("echo", EchoArgs { message: "hello".into() }).await?;
    /// let status: Status = client.call_tool("status", ()).structured().await?;
    /// ```
    ///
    /// See [`ToolCall`] for a deadline, metadata, and tasks.
    pub fn call_tool(&self, name: impl Into<String>, arguments: impl Serialize) -> ToolCall<'_, C> {
        let arguments = Arguments::from_struct(arguments).map_err(Error::from);
        ToolCall::new(self, name.into(), arguments)
    }

    /// List available resources with optional pagination
    pub async fn list_resources(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListResourcesResult> {
        self.request_once(ClientRequest::list_resources(cursor.into()))
            .await
    }

    /// List resource templates with optional pagination
    pub async fn list_resource_templates(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListResourceTemplatesResult> {
        self.request_once(ClientRequest::list_resource_templates(cursor.into()))
            .await
    }

    /// Read a resource by URI
    pub async fn read_resource(&self, uri: impl Into<String> + Send) -> Result<ReadResourceResult> {
        self.request_with_input(ClientRequest::read_resource(uri), None)
            .await
    }

    /// List available prompts with optional pagination
    pub async fn list_prompts(
        &self,
        cursor: impl Into<Option<Cursor>> + Send,
    ) -> Result<ListPromptsResult> {
        self.request_once(ClientRequest::list_prompts(cursor.into()))
            .await
    }

    /// Get a prompt by name with optional arguments
    pub async fn get_prompt(
        &self,
        name: impl Into<String> + Send,
        arguments: Option<HashMap<String, String>>,
    ) -> Result<GetPromptResult> {
        self.request_with_input(ClientRequest::get_prompt(name, arguments), None)
            .await
    }

    /// Handle completion requests
    pub async fn complete(
        &self,
        reference: Reference,
        argument: ArgumentInfo,
        context: Option<CompleteContext>,
    ) -> Result<CompleteResult> {
        self.request_once(ClientRequest::complete(reference, argument, context))
            .await
    }

    /// Set the logging level
    ///
    /// A legacy connection sends `logging/setLevel`. A modern connection
    /// sets the log level of each later request instead, in its `_meta`.
    pub async fn set_level(&self, level: LoggingLevel) -> Result<()> {
        if let Some(legacy) = self.legacy() {
            return legacy.set_level(level).await;
        }
        self.requests.set_modern_log_level(level);
        Ok(())
    }

    /// Subscribe to the changes that `filter` selects.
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
    /// Returns an error when the client has not run [`Self::init`], when the
    /// server refuses the subscription, or when it sends no acknowledgment
    /// before the request deadline of the client.
    pub async fn listen(&self, filter: SubscriptionFilter) -> Result<Subscription> {
        let (connection, established) = self
            .connection
            .as_ref()
            .and_then(|connection| Some((connection, connection.established.as_ref()?)))
            .ok_or_else(|| Error::InvalidRequest("listen needs an initialized client".into()))?;
        let subscriptions = &connection.subscriptions;
        if let Some(legacy) = self.legacy() {
            let capabilities = &established.server.capabilities;
            return legacy.listen(subscriptions, capabilities, &filter).await;
        }
        Subscription::open(&self.requests, subscriptions, filter).await
    }

    /// Return the state of a task. Tasks extension only.
    pub async fn get_task(&self, task_id: impl Into<String> + Send) -> Result<Task> {
        self.request_once(ClientRequest::get_task(task_id)).await
    }

    /// Answer the input requests of a task. Tasks extension only.
    pub async fn update_task(
        &self,
        task_id: impl Into<String> + Send,
        input_responses: InputResponses,
    ) -> Result<()> {
        self.request_once::<EmptyResult>(ClientRequest::update_task(task_id, input_responses))
            .await
            .map(drop)
    }

    /// Ask the server to cancel a task. Cancellation is cooperative: the task
    /// may still finish. Tasks extension only.
    pub async fn cancel_task(&self, task_id: impl Into<String> + Send) -> Result<()> {
        self.request_once::<EmptyResult>(ClientRequest::cancel_task(task_id))
            .await
            .map(drop)
    }
}
