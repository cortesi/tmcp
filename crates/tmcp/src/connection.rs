use std::collections::HashMap;

use async_trait::async_trait;
use serde::Serialize;
use tracing::info;

use crate::{
    Error, Result, ToolError,
    context::{ClientCtx, ServerCtx},
    custom::CUSTOM_PAYLOAD_LIMIT,
    schema::{
        self, CallToolResponse, CallToolResult, ClientRequest, Cursor, ElicitRequestParams,
        ElicitResult, GetPromptResult, ListPromptsResult, ListResourceTemplatesResult,
        ListResourcesResult, ListRootsResult, ListTasksResult, ListToolsResult, LoggingLevel,
        ReadResourceResult, ServerDescription, ServerRequest,
    },
};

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

    /// Respond to a ping request from the server
    async fn pong(&self, _context: &ClientCtx) -> Result<()> {
        Ok(())
    }

    /// Handle a sampling request from the server by creating a message.
    async fn create_message(
        &self,
        _context: &ClientCtx,
        _method: &str,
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

    /// Retrieve the state of a task.
    async fn get_task(
        &self,
        _context: &ClientCtx,
        _task_id: String,
    ) -> Result<schema::GetTaskResult> {
        Err(Error::InvalidRequest("get_task not implemented".into()))
    }

    /// Retrieve the result of a completed task.
    async fn get_task_payload(
        &self,
        _context: &ClientCtx,
        _task_id: String,
    ) -> Result<schema::GetTaskPayloadResult> {
        Err(Error::InvalidRequest(
            "get_task_payload not implemented".into(),
        ))
    }

    /// List tasks.
    async fn list_tasks(
        &self,
        _context: &ClientCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListTasksResult> {
        Ok(ListTasksResult::default())
    }

    /// Cancel a task by ID.
    async fn cancel_task(
        &self,
        _context: &ClientCtx,
        _task_id: String,
    ) -> Result<schema::CancelTaskResult> {
        Err(Error::InvalidRequest("cancel_task not implemented".into()))
    }

    /// Handle a notification sent from the server
    ///
    /// The default implementation ignores the notification. Implementations
    /// can override this method to react to server-initiated notifications.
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
    /// The default implementation matches on the request variant and calls the
    /// corresponding trait method. You can override this to implement
    /// global behaviors (middleware, logging) or to handle custom request
    /// types before delegating to the default logic.
    async fn handle_request(
        &self,
        context: &ClientCtx,
        request: ServerRequest,
        method: &str,
    ) -> Result<serde_json::Value> {
        match request {
            ServerRequest::Ping { _meta: _ } => {
                info!("Server sent ping request, sending pong");
                empty_result(self.pong(context).await)
            }
            ServerRequest::CreateMessage(params) => {
                serialize_result(self.create_message(context, method, *params).await)
            }
            ServerRequest::ListRoots { _meta: _ } => {
                serialize_result(self.list_roots(context).await)
            }
            ServerRequest::Elicit(params) => serialize_result(self.elicit(context, *params).await),
            ServerRequest::GetTask { task_id, _meta: _ } => {
                serialize_result(self.get_task(context, task_id).await)
            }
            ServerRequest::GetTaskPayload { task_id, _meta: _ } => {
                serialize_result(self.get_task_payload(context, task_id).await)
            }
            ServerRequest::ListTasks { cursor, _meta: _ } => {
                serialize_result(self.list_tasks(context, cursor).await)
            }
            ServerRequest::CancelTask { task_id, _meta: _ } => {
                serialize_result(self.cancel_task(context, task_id).await)
            }
        }
    }
}

/// Handler trait for implementing MCP servers.
///
/// This trait defines how a server responds to client requests. Each client
/// connection gets its own handler instance, created by the factory function
/// passed to [`crate::Server::new`].
///
/// # Default Behavior Philosophy
///
/// Methods follow a consistent default behavior pattern based on their purpose:
///
/// **Listing methods** return empty results by default. This means a minimal
/// server implementation automatically advertises no capabilities until you
/// override these:
/// - [`list_tools`](Self::list_tools) → empty tool list
/// - [`list_resources`](Self::list_resources) → empty resource list
/// - [`list_prompts`](Self::list_prompts) → empty prompt list
///
/// **Dispatch methods** return errors by default. If a client requests
/// something you haven't implemented, they get a clear error rather than silent
/// failure:
/// - [`call_tool`](Self::call_tool) → `Error::ToolNotFound`
/// - [`read_resource`](Self::read_resource) → `Error::ResourceNotFound`
/// - [`get_prompt`](Self::get_prompt) → handler error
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
/// - Per-connection state beyond what the macro provides
/// - Resources, prompts, or other MCP features beyond tools
/// - Fine-grained control over error handling
#[async_trait]
pub trait ServerHandler: Send + Sync {
    /// Called after the client has completed the initialize handshake.
    ///
    /// # Arguments
    /// * `context` - The server context
    /// * `remote_addr` - The remote address ("stdio" for stdio connections)
    async fn on_connect(&self, _context: &ServerCtx, _remote_addr: &str) -> Result<()> {
        Ok(())
    }

    /// Called when the server is shutting down
    async fn on_shutdown(&self) -> Result<()> {
        Ok(())
    }

    /// Describe the server: its software, its capabilities, and its
    /// instructions.
    ///
    /// The framework answers `server/discover` and the legacy `initialize`
    /// handshake from the description, and sets its protocol versions. The
    /// request context of `context` gives the version and the client
    /// capabilities of the request that asks.
    async fn describe(&self, context: &ServerCtx) -> Result<ServerDescription>;

    /// Called during the legacy `initialize` handshake, after
    /// [`Self::describe`] and before the response.
    ///
    /// The request context of `context` holds the negotiated version and the
    /// client capabilities and identity. An error fails the handshake. The
    /// modern era has no handshake, so this hook goes away with the legacy
    /// era.
    async fn on_legacy_initialize(&self, _context: &ServerCtx) -> Result<()> {
        Ok(())
    }

    /// Respond to a ping request from the client
    async fn pong(&self, _context: &ServerCtx) -> Result<()> {
        Ok(())
    }

    /// List available tools
    async fn list_tools(
        &self,
        _context: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListToolsResult> {
        Ok(ListToolsResult::default())
    }

    /// Call a tool
    async fn call_tool(
        &self,
        _context: &ServerCtx,
        name: String,
        _arguments: Option<crate::Arguments>,
        _task: Option<schema::TaskMetadata>,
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

    /// Subscribe to resource updates. Legacy only: a modern client
    /// subscribes with `subscriptions/listen` (see
    /// [`Self::resource_subscriptions_changed`]).
    async fn subscribe_resource(&self, _context: &ServerCtx, _uri: String) -> Result<()> {
        Ok(())
    }

    /// Unsubscribe from resource updates. Legacy only.
    async fn unsubscribe_resource(&self, _context: &ServerCtx, _uri: String) -> Result<()> {
        Ok(())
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

    /// Handle completion request
    async fn complete(
        &self,
        _context: &ServerCtx,
        _reference: schema::Reference,
        _argument: schema::ArgumentInfo,
        _context_info: Option<schema::CompleteContext>,
    ) -> Result<schema::CompleteResult> {
        Ok(schema::CompleteResult {
            completion: schema::CompletionInfo {
                values: vec![],
                total: None,
                has_more: None,
            },
            _meta: None,
            _extra: Default::default(),
        })
    }

    /// Set logging level
    async fn set_level(&self, _context: &ServerCtx, _level: LoggingLevel) -> Result<()> {
        Ok(())
    }

    /// List roots (for server-initiated roots/list request)
    async fn list_roots(&self, _context: &ServerCtx) -> Result<ListRootsResult> {
        Ok(ListRootsResult {
            roots: vec![],
            _meta: None,
            _extra: Default::default(),
        })
    }

    /// Handle sampling/createMessage request from server
    async fn create_message(
        &self,
        _context: &ServerCtx,
        _params: schema::CreateMessageParams,
    ) -> Result<schema::CreateMessageResult> {
        Err(Error::MethodNotFound("sampling/createMessage".to_string()))
    }

    /// Retrieve the state of a task.
    async fn get_task(
        &self,
        _context: &ServerCtx,
        _task_id: String,
    ) -> Result<schema::GetTaskResult> {
        Err(Error::InvalidRequest("get_task not implemented".into()))
    }

    /// Retrieve the result of a completed task.
    async fn get_task_payload(
        &self,
        _context: &ServerCtx,
        _task_id: String,
    ) -> Result<schema::GetTaskPayloadResult> {
        Err(Error::InvalidRequest(
            "get_task_payload not implemented".into(),
        ))
    }

    /// List tasks (for server-initiated tasks/list request)
    async fn list_tasks(
        &self,
        _context: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListTasksResult> {
        Ok(ListTasksResult::default())
    }

    /// Cancel a task by ID.
    async fn cancel_task(
        &self,
        _context: &ServerCtx,
        _task_id: String,
    ) -> Result<schema::CancelTaskResult> {
        Err(Error::InvalidRequest("cancel_task not implemented".into()))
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

    /// Called when the resources that the subscriptions of a modern client
    /// follow change, with all of them.
    ///
    /// A server that watches its resources only while someone follows them
    /// uses it to start and stop watching. A legacy connection calls
    /// [`Self::subscribe_resource`] and [`Self::unsubscribe_resource`]
    /// instead.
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
    /// The default implementation matches on the request variant and calls the
    /// corresponding trait method. You can override this to implement
    /// global behaviors (middleware, logging) or to handle custom request
    /// types before delegating to the default logic.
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
            | ClientRequest::SubscriptionsListen { .. } => Err(Error::InvalidRequest(format!(
                "{} is handled by the connection",
                request.method()
            ))),
            ClientRequest::Ping { .. } => {
                info!("Server received ping request, sending automatic response");
                empty_result(self.pong(context).await)
            }
            ClientRequest::ListTools { cursor, _meta: _ } => {
                serialize_result(self.list_tools(context, cursor).await)
            }
            ClientRequest::CallTool {
                name,
                arguments,
                task,
                _meta,
                ..
            } => {
                // A protocol extension reads its own `_meta` key from the
                // call context, so preserve the other fields alongside the
                // progress token.
                let call_context = match _meta {
                    Some(meta) => {
                        let context = meta.progress_token.map_or_else(
                            || context.clone(),
                            |token| context.with_progress_token(token),
                        );
                        if meta.other.is_empty() {
                            context
                        } else {
                            context.with_request_meta(meta.other)
                        }
                    }
                    None => context.clone(),
                };
                let result = self.call_tool(&call_context, name, arguments, task).await;
                match result {
                    Ok(result) => serialize_result(Ok(result)),
                    Err(Error::InvalidParams(message)) => {
                        let tool_result: CallToolResult = ToolError::invalid_input(message).into();
                        serialize_result(Ok(CallToolResponse::from(tool_result)))
                    }
                    Err(err) => Err(err),
                }
            }
            ClientRequest::ListResources { cursor, _meta: _ } => {
                serialize_result(self.list_resources(context, cursor).await)
            }
            ClientRequest::ListResourceTemplates { cursor, _meta: _ } => {
                serialize_result(self.list_resource_templates(context, cursor).await)
            }
            ClientRequest::ReadResource { uri, .. } => {
                serialize_result(self.read_resource(context, uri).await)
            }
            ClientRequest::Subscribe { uri, _meta: _ } => {
                empty_result(self.subscribe_resource(context, uri).await)
            }
            ClientRequest::Unsubscribe { uri, _meta: _ } => {
                empty_result(self.unsubscribe_resource(context, uri).await)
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
            } => serialize_result(
                self.complete(context, reference, argument, completion_context)
                    .await,
            ),
            ClientRequest::SetLevel { level, _meta: _ } => {
                empty_result(self.set_level(context, level).await)
            }
            ClientRequest::GetTask { task_id, _meta: _ } => {
                serialize_result(self.get_task(context, task_id).await)
            }
            ClientRequest::GetTaskPayload { task_id, _meta: _ } => {
                serialize_result(self.get_task_payload(context, task_id).await)
            }
            ClientRequest::ListTasks { cursor, _meta: _ } => {
                serialize_result(self.list_tasks(context, cursor).await)
            }
            ClientRequest::CancelTask { task_id, _meta: _ } => {
                serialize_result(self.cancel_task(context, task_id).await)
            }
        }
    }
}

/// Serialize a handler result into JSON for a JSON-RPC response.
fn serialize_result<T: Serialize>(result: Result<T>) -> Result<serde_json::Value> {
    result.and_then(|value| serde_json::to_value(value).map_err(Into::into))
}

/// Convert a unit result into an empty JSON object response.
fn empty_result(result: Result<()>) -> Result<serde_json::Value> {
    result.map(|_| serde_json::json!({}))
}
