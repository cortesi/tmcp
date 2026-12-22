use std::collections::HashMap;

use async_trait::async_trait;
use serde::Serialize;

use crate::{
    Error, Result, TaskStore, ToolError,
    context::{ClientCtx, ServerCtx},
    custom::CUSTOM_PAYLOAD_LIMIT,
    schema::{
        self, CallToolResponse, CallToolResult, ClientRequest, Cursor, ElicitRequestParams,
        ElicitResult, GetPromptResult, ListPromptsResult, ListResourceTemplatesResult,
        ListResourcesResult, ListToolsResult, ReadResourceResult, ServerDescription, ServerRequest,
    },
    tasks::unknown_task,
};

/// The most values that one completion result carries.
const MAX_COMPLETION_VALUES: usize = 100;

/// Handler trait that client implementers must implement.
///
/// Each client connection will have its own instance of the implementation.
/// All methods take `&self` to allow concurrent request handling.
/// Implementations should use interior mutability (`Arc<Mutex<_>>`,
/// `RwLock<_>`, etc.) for any mutable state.
#[async_trait]
pub trait ClientHandler: Send + Sync {
    /// Called after the initialization handshake completes.
    async fn on_connect(&self, _context: &ClientCtx) -> Result<()> {
        Ok(())
    }

    /// Called when the connection is being closed
    async fn on_shutdown(&self, _context: &ClientCtx) -> Result<()> {
        Ok(())
    }

    /// Handle a sampling request from the server by creating a message.
    async fn create_message(
        &self,
        _context: &ClientCtx,
        _params: schema::CreateMessageParams,
    ) -> Result<schema::CreateMessageResult> {
        Err(Error::InvalidRequest(
            "create_message not implemented".into(),
        ))
    }

    /// Handle a server request for the client's filesystem roots.
    async fn list_roots(&self, _context: &ClientCtx) -> Result<schema::ListRootsResult> {
        Err(Error::InvalidRequest("list_roots not implemented".into()))
    }

    /// Handle an elicitation request from the server for user input.
    async fn elicit(
        &self,
        _context: &ClientCtx,
        _params: ElicitRequestParams,
    ) -> Result<ElicitResult> {
        Err(Error::InvalidRequest("elicit not implemented".into()))
    }

    /// Handle a notification sent from the server
    ///
    /// The default implementation ignores the notification. Implementations
    /// can override this method to react to server-initiated notifications.
    ///
    /// The connection reads the next message after this method returns, so a
    /// handler sees the notifications of a request before its response. Do
    /// not wait here for a request of the same client: spawn a task instead.
    async fn notification(
        &self,
        _context: &ClientCtx,
        _notification: schema::ServerNotification,
    ) -> Result<()> {
        Ok(())
    }

    /// Handle a request from the server with a method outside the MCP schema.
    ///
    /// A legacy server sends it with
    /// [`LegacyCtx::send_request`](crate::legacy::LegacyCtx::send_request). The
    /// modern era has no requests from server to client. `params` holds the
    /// params object of the request, with its `_meta`, or `None` for a
    /// request without params. Return a JSON object: the server decodes it as
    /// the result. An error goes to the server as a JSON-RPC error.
    ///
    /// The context gives the request ID and the cancellation of the request.
    /// After the server cancels the request, the client sends no response.
    ///
    /// The default implementation refuses each method with
    /// [`Error::MethodNotFound`].
    async fn custom_request(
        &self,
        _context: &ClientCtx,
        method: &str,
        _params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        Err(Error::MethodNotFound(method.to_owned()))
    }

    /// Return the largest params of a custom request that this client
    /// accepts, in bytes of JSON.
    ///
    /// A custom request with larger params gets an invalid-params error, and
    /// [`Self::custom_request`] does not see it. The default is
    /// [`CUSTOM_PAYLOAD_LIMIT`].
    fn custom_request_limit(&self) -> usize {
        CUSTOM_PAYLOAD_LIMIT
    }

    /// Dispatches a parsed server request to the appropriate handler method.
    ///
    /// The default implementation answers a ping, and calls the trait method
    /// of each other request. You can override this to implement
    /// global behaviors (middleware, logging) or to handle custom request
    /// types before delegating to the default logic.
    async fn handle_request(
        &self,
        context: &ClientCtx,
        request: ServerRequest,
    ) -> Result<serde_json::Value> {
        match request {
            ServerRequest::Ping { _meta: _ } => empty_result(Ok(())),
            ServerRequest::CreateMessage(params) => {
                serialize_result(self.create_message(context, *params).await)
            }
            ServerRequest::ListRoots { _meta: _ } => {
                serialize_result(self.list_roots(context).await)
            }
            ServerRequest::Elicit(params) => serialize_result(self.elicit(context, *params).await),
        }
    }
}

/// Handler trait for implementing MCP servers.
///
/// This trait defines how a server responds to client requests. The factory
/// passed to [`crate::Server::new`] creates one handler for each stdio, stream,
/// TCP, or Unix connection, and for each legacy HTTP session. All modern HTTP
/// requests of a server share one handler, so do not keep the state of a client
/// in it: key such state by the
/// [`RequestPrincipal`](crate::RequestPrincipal) in [`ServerCtx::extensions`].
///
/// # Default Behavior Philosophy
///
/// Methods follow a consistent default behavior pattern based on their purpose:
///
/// **Listing methods** return empty lists by default. Overriding one does not
/// advertise it: declare the capability in [`describe`](Self::describe).
/// - [`list_tools`](Self::list_tools) → empty tool list
/// - [`list_resources`](Self::list_resources) → empty resource list
/// - [`list_prompts`](Self::list_prompts) → empty prompt list
///
/// **Dispatch methods** return errors by default. If a client requests
/// something you haven't implemented, they get a clear error rather than silent
/// failure:
/// - [`call_tool`](Self::call_tool) → `Error::ToolNotFound`
/// - [`read_resource`](Self::read_resource) → `Error::ResourceNotFound`
/// - [`get_prompt`](Self::get_prompt) → `Error::PromptNotFound`
///
/// **Lifecycle methods** are no-ops by default, allowing you to hook into
/// events only when needed:
/// - [`on_connect`](Self::on_connect), [`on_shutdown`](Self::on_shutdown)
/// - [`notification`](Self::notification)
///
/// # Concurrency
///
/// All methods take `&self` to allow concurrent request handling from the same
/// client. For mutable state, use interior mutability patterns like
/// `Arc<Mutex<_>>` or `RwLock<_>`.
///
/// # Choosing Between Trait and Macro
///
/// For simple servers with just tools, consider the
/// [`#[mcp_server]`](crate::mcp_server) macro which generates the trait
/// implementation automatically. Use this trait directly when you need:
/// - A custom [`describe`](Self::describe) (capabilities that depend on the
///   server's state)
/// - Resources, prompts, or other MCP features beyond tools
/// - Fine-grained control over error handling
#[async_trait]
pub trait ServerHandler: Send + Sync {
    /// Called once for each handler, before its first request and before
    /// [`Self::describe`].
    ///
    /// The context is that of the first modern request, or of the legacy
    /// `initialize` handshake, so it gives the version, the capabilities, and
    /// the identity of the client: [`ServerCtx::request_context`] and
    /// [`ServerCtx::client_capabilities`] are always `Some` here. The request
    /// waits for this method: an error answers it, and then closes the
    /// connection.
    ///
    /// A server can keep a clone of the context for later notifications to the
    /// client. The progress and the log messages of the request end with this
    /// method; [`LegacyCtx::notify`](crate::legacy::LegacyCtx::notify) sends
    /// them later.
    ///
    /// In the legacy era, the method may send requests to the client, but some
    /// clients refuse them until the handshake is over, and notifications go
    /// out only after it. React to
    /// [`ClientNotification::Initialized`](schema::ClientNotification) in
    /// [`Self::notification`] to ask later. A modern client gets input requests
    /// only from `tools/call`, `prompts/get`, and `resources/read`.
    ///
    /// The modern requests of an HTTP server share one handler, which sees the
    /// first request of any client. An error then answers that request, and the
    /// next request creates another handler.
    ///
    /// `remote_addr` is the address of a TCP client, the path of the socket
    /// for a Unix one, "stdio" for a stdio connection, "http" for the shared
    /// HTTP handler, an address that starts with "http:" for a legacy HTTP
    /// session, and "unknown" for a stream that the caller passes in.
    async fn on_connect(&self, _context: &ServerCtx, _remote_addr: &str) -> Result<()> {
        Ok(())
    }

    /// Called once when the connection has ended, or when the HTTP server of
    /// a shared handler stops, after the last request.
    async fn on_shutdown(&self) -> Result<()> {
        Ok(())
    }

    /// Describe the server: its software, its capabilities, and its
    /// instructions.
    ///
    /// A modern request for a feature that the capabilities leave out, such
    /// as `prompts/list` without prompts, gets [`Error::MethodNotFound`], and
    /// does not reach the handler.
    ///
    /// The framework answers `server/discover` and the legacy `initialize`
    /// handshake from the description, and sets its protocol versions. The
    /// request context of `context` gives the version and the client
    /// capabilities of the request that asks.
    async fn describe(&self, context: &ServerCtx) -> Result<ServerDescription>;

    /// List available tools
    async fn list_tools(
        &self,
        _context: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListToolsResult> {
        Ok(ListToolsResult::default())
    }

    /// Call a tool.
    ///
    /// A tool may answer with a task handle, `CallToolResponse::Task`, only
    /// when [`ServerCtx::accepts_tasks`] holds; the server refuses a task for
    /// any other request with `-32021`, which names the Tasks extension.
    async fn call_tool(
        &self,
        _context: &ServerCtx,
        name: String,
        _arguments: Option<crate::Arguments>,
    ) -> Result<CallToolResponse> {
        Err(Error::ToolNotFound(name))
    }

    /// List available resources
    async fn list_resources(
        &self,
        _context: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListResourcesResult> {
        Ok(ListResourcesResult::new())
    }

    /// List resource templates
    async fn list_resource_templates(
        &self,
        _context: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListResourceTemplatesResult> {
        Ok(ListResourceTemplatesResult::new())
    }

    /// Read a resource
    async fn read_resource(&self, _context: &ServerCtx, uri: String) -> Result<ReadResourceResult> {
        Err(Error::ResourceNotFound { uri })
    }

    /// List available prompts
    async fn list_prompts(
        &self,
        _context: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListPromptsResult> {
        Ok(ListPromptsResult::new())
    }

    /// Get a prompt
    async fn get_prompt(
        &self,
        _context: &ServerCtx,
        name: String,
        _arguments: Option<HashMap<String, String>>,
    ) -> Result<GetPromptResult> {
        Err(Error::PromptNotFound(name))
    }

    /// Complete an argument of a prompt or a resource template, for
    /// `completion/complete`.
    ///
    /// A result carries at most 100 values: the server cuts a longer list and
    /// sets `has_more`.
    async fn complete(
        &self,
        _context: &ServerCtx,
        _reference: schema::Reference,
        _argument: schema::ArgumentInfo,
        _context_info: Option<schema::CompleteContext>,
    ) -> Result<schema::CompleteResult> {
        Err(Error::MethodNotFound("completion/complete".to_owned()))
    }

    /// Return the store of the tasks that the tools of this server create.
    ///
    /// A server with a store declares the Tasks extension to modern clients,
    /// and the store serves [`Self::get_task`], [`Self::update_task`], and
    /// [`Self::cancel_task`].
    ///
    /// A server that keeps its tasks itself, for example in a job queue,
    /// returns `None`. It implements the three methods, declares the
    /// extension in [`Self::describe`] with
    /// [`with_tasks`](ServerDescription::with_tasks), and answers a tool call
    /// with a [`Task`](schema::Task) of its own. To tell subscribed clients
    /// about a change, it passes
    /// [`ServerNotification::task_status`](schema::ServerNotification::task_status)
    /// to [`ServerCtx::notify`] of any context of the connection.
    fn tasks(&self) -> Option<&TaskStore> {
        None
    }

    /// Return the state of the task `task_id`, for `tasks/get`. Tasks
    /// extension only.
    ///
    /// The server calls it only for a request that declared the extension.
    /// An unknown task, or one that another principal owns, is
    /// `Error::InvalidParams`. The default reads the store of
    /// [`Self::tasks`].
    async fn get_task(&self, context: &ServerCtx, task_id: String) -> Result<schema::Task> {
        match self.tasks() {
            Some(tasks) => tasks.get(context, &task_id),
            None => Err(unknown_task(&task_id)),
        }
    }

    /// Answer the input requests of the task `task_id`, for `tasks/update`.
    /// Tasks extension only.
    ///
    /// Answers to keys that are not outstanding are ignored, so a server
    /// whose tasks ask for no input only checks that the task exists. The
    /// default updates the store of [`Self::tasks`].
    async fn update_task(
        &self,
        context: &ServerCtx,
        task_id: String,
        input_responses: schema::InputResponses,
    ) -> Result<()> {
        match self.tasks() {
            Some(tasks) => tasks.update(context, &task_id, input_responses),
            None => Err(unknown_task(&task_id)),
        }
    }

    /// Ask to cancel the task `task_id`, for `tasks/cancel`. Tasks extension
    /// only.
    ///
    /// Cancellation is cooperative: a task may go on after this returns, and
    /// may still reach another final status. The default cancels the task in
    /// the store of [`Self::tasks`], which drops its work.
    async fn cancel_task(&self, context: &ServerCtx, task_id: String) -> Result<()> {
        match self.tasks() {
            Some(tasks) => tasks.cancel(context, &task_id),
            None => Err(unknown_task(&task_id)),
        }
    }

    /// Handle a notification sent from the client
    ///
    /// The default implementation ignores the notification. Servers can
    /// override this to react to client-initiated notifications such as
    /// progress updates or cancellations.
    async fn notification(
        &self,
        _context: &ServerCtx,
        _notification: schema::ClientNotification,
    ) -> Result<()> {
        Ok(())
    }

    /// Called when the set of resources that the client follows changes, with
    /// all of them.
    ///
    /// The set is the union over the open `subscriptions/listen` requests of
    /// the connection, or of all modern HTTP clients, and the
    /// `resources/subscribe` requests of a legacy client. A followed URI also
    /// covers the resources below it. The calls come one at a time, in order,
    /// and the last one before [`Self::on_shutdown`] has an empty set, so a
    /// server can watch its resources only while someone follows them.
    ///
    /// An error refuses the subscription that made the change.
    async fn resource_subscriptions_changed(
        &self,
        _context: &ServerCtx,
        _uris: &[String],
    ) -> Result<()> {
        Ok(())
    }

    /// Handle a request from the client with a method outside the MCP schema.
    ///
    /// A client sends it with
    /// [`Client::send_request`](crate::Client::send_request), in both eras.
    /// `params` holds the params object of the request, with its `_meta`, or
    /// `None` for a request without params. Return a JSON object: the client
    /// decodes it as the result. An error goes to the client as a
    /// JSON-RPC error.
    ///
    /// The context gives the request ID, its cancellation, and its request
    /// context. Declare the methods that the server answers as a capability
    /// extension in [`Self::describe`].
    ///
    /// The default implementation refuses each method with
    /// [`Error::MethodNotFound`].
    async fn custom_request(
        &self,
        _context: &ServerCtx,
        method: &str,
        _params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        Err(Error::MethodNotFound(method.to_owned()))
    }

    /// Return the largest params of a custom request that this server
    /// accepts, in bytes of JSON.
    ///
    /// A custom request with larger params gets an invalid-params error, and
    /// [`Self::custom_request`] does not see it. The default is
    /// [`CUSTOM_PAYLOAD_LIMIT`].
    fn custom_request_limit(&self) -> usize {
        CUSTOM_PAYLOAD_LIMIT
    }

    /// Dispatches a parsed client request to the appropriate handler method.
    ///
    /// The default implementation answers `ping` and `logging/setLevel`: the
    /// connection keeps the level and filters its log messages by it. For
    /// each other request it calls the trait method. The context carries the
    /// progress token and the other `_meta` fields of the request. You can
    /// override this to implement global behaviors (middleware, logging) or to
    /// handle custom request types before delegating to the default logic.
    async fn handle_request(
        &self,
        context: &ServerCtx,
        request: ClientRequest,
    ) -> Result<serde_json::Value> {
        match request {
            // The connection answers the handshake, discovery, and
            // subscriptions itself; they never reach this dispatch.
            ClientRequest::Initialize { .. }
            | ClientRequest::Discover { .. }
            | ClientRequest::SubscriptionsListen { .. }
            | ClientRequest::Subscribe { .. }
            | ClientRequest::Unsubscribe { .. } => Err(Error::InvalidRequest(format!(
                "{} is handled by the connection",
                request.method()
            ))),
            ClientRequest::Ping { .. } | ClientRequest::SetLevel { .. } => empty_result(Ok(())),
            ClientRequest::ListTools { cursor, _meta: _ } => {
                serialize_result(self.list_tools(context, cursor).await)
            }
            ClientRequest::CallTool {
                name, arguments, ..
            } => serialize_result(invalid_params_as_result(
                self.call_tool(context, name, arguments).await,
            )),
            ClientRequest::ListResources { cursor, _meta: _ } => {
                serialize_result(self.list_resources(context, cursor).await)
            }
            ClientRequest::ListResourceTemplates { cursor, _meta: _ } => {
                serialize_result(self.list_resource_templates(context, cursor).await)
            }
            ClientRequest::ReadResource { uri, .. } => {
                serialize_result(self.read_resource(context, uri).await)
            }
            ClientRequest::ListPrompts { cursor, _meta: _ } => {
                serialize_result(self.list_prompts(context, cursor).await)
            }
            ClientRequest::GetPrompt {
                name, arguments, ..
            } => serialize_result(self.get_prompt(context, name, arguments).await),
            ClientRequest::Complete {
                reference,
                argument,
                context: completion_context,
                _meta: _,
            } => {
                let mut result = self
                    .complete(context, reference, argument, completion_context)
                    .await?;
                if result.completion.values.len() > MAX_COMPLETION_VALUES {
                    result.completion.values.truncate(MAX_COMPLETION_VALUES);
                    result.completion.has_more = Some(true);
                }
                serialize_result(Ok(result))
            }
            ClientRequest::GetTask { task_id, _meta: _ } => {
                serialize_result(self.get_task(context, task_id).await)
            }
            ClientRequest::UpdateTask {
                task_id,
                input_responses,
                _meta: _,
            } => empty_result(self.update_task(context, task_id, input_responses).await),
            ClientRequest::CancelTask { task_id, _meta: _ } => {
                empty_result(self.cancel_task(context, task_id).await)
            }
        }
    }
}

/// Return the outcome of a tool with an invalid-params error as a tool
/// result: the model can correct its arguments, so it sees the error.
pub fn invalid_params_as_result<T: From<CallToolResult>>(outcome: Result<T>) -> Result<T> {
    match outcome {
        Err(error @ Error::InvalidParams(_)) => {
            CallToolResult::try_from(ToolError::from(error)).map(T::from)
        }
        outcome => outcome,
    }
}

/// Return the description of `handler` for the request of `context`.
///
/// A handler with a task store declares the Tasks extension. The extension is
/// modern only, so a legacy client does not see it.
pub async fn describe(
    handler: &(impl ServerHandler + ?Sized),
    context: &ServerCtx,
) -> Result<ServerDescription> {
    let description = handler.describe(context).await?;
    Ok(
        if context.era() == schema::Era::Modern && handler.tasks().is_some() {
            description.with_tasks()
        } else {
            description
        },
    )
}

/// Serialize a handler result into JSON for a JSON-RPC response.
fn serialize_result<T: Serialize>(result: Result<T>) -> Result<serde_json::Value> {
    result.and_then(|value| serde_json::to_value(value).map_err(Into::into))
}

/// Convert a unit result into an empty JSON object response.
fn empty_result(result: Result<()>) -> Result<serde_json::Value> {
    result.map(|_| serde_json::json!({}))
}
