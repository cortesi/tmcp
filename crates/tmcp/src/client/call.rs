//! Tool calls, and the requests that go through rounds of client input.

use std::{
    collections::HashSet,
    future::{Future, IntoFuture},
    pin::Pin,
    time::Duration,
};

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::{
    runtime::Handle,
    time::{sleep, timeout},
};
use tracing::debug;

use super::Client;
use crate::{
    Arguments, Error, Result,
    connection::ClientHandler,
    request_handler::{RequestHandler, error_from_response, timeout_millis},
    schema::{
        CallToolResponse, CallToolResult, ClientRequest, EmptyResult, ProgressToken, RequestMeta,
        Task, TaskState, ToolResultDecodeError, ToolResultExtractError, ToolResultMode,
    },
};

/// The poll interval of a task that suggests none, in milliseconds.
const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;

/// The shortest poll interval that the client honors, in milliseconds.
const MIN_POLL_INTERVAL_MS: u64 = 10;

/// A tool call, from [`Client::call_tool`].
///
/// Await it for the [`CallToolResult`]. The `with_` methods configure the call
/// first, and [`structured`](Self::structured) and
/// [`response`](Self::response) await another form of the result:
///
/// ```ignore
/// let result = client.call_tool("echo", args).await?;
/// let sum: Sum = client.call_tool("add", args).structured().await?;
/// let result = client
///     .call_tool("build", args)
///     .with_timeout(Duration::from_secs(600))
///     .await?;
/// ```
///
/// The call does nothing until it is awaited. It then sends the request, asks
/// the client handler for each input that the server needs, and waits for the
/// task when the server answers with one. Dropping it cancels the request, or
/// the task that it waits for.
///
/// Functions that take a [`Future`], and not an [`IntoFuture`], need
/// `into_future()`.
#[must_use = "a tool call does nothing until it is awaited"]
pub struct ToolCall<'a, C: ClientHandler = ()> {
    /// The client that makes the call.
    client: &'a Client<C>,
    /// The name of the tool.
    name: String,
    /// The arguments, or the error of their serialization.
    arguments: Result<Arguments>,
    /// The deadline of the whole call.
    timeout: Option<Duration>,
    /// The metadata of the request.
    meta: Option<RequestMeta>,
}

impl<'a, C: ClientHandler + 'static> ToolCall<'a, C> {
    /// Prepare a call.
    pub(super) fn new(client: &'a Client<C>, name: String, arguments: Result<Arguments>) -> Self {
        Self {
            client,
            name,
            arguments,
            timeout: None,
            meta: None,
        }
    }

    /// Set the deadline of the whole call, with its rounds of client input and
    /// the wait for its task. A call past it is cancelled, and fails with
    /// [`Error::Timeout`]. A zero duration disables every deadline of the
    /// call.
    ///
    /// Without it, each request of the call has the default deadline of the
    /// client, and the call as a whole has none. See
    /// [`Client::with_request_timeout`].
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Ask the server for progress notifications with this token. They go to
    /// [`ClientHandler::notification`].
    pub fn with_progress_token(mut self, token: impl Into<ProgressToken>) -> Self {
        self.meta.get_or_insert_default().progress_token = Some(token.into());
        self
    }

    /// Add a field to the `_meta` of the request.
    pub fn with_meta(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.meta
            .get_or_insert_default()
            .other
            .insert(key.into(), value.into());
        self
    }

    /// Call the tool, and decode the structured content of its result.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ToolExecutionFailed`] when the result is a tool error,
    /// and [`Error::JsonParse`] when it has no structured content or the
    /// content does not decode as `T`.
    pub async fn structured<T: DeserializeOwned>(self) -> Result<T> {
        let name = self.name.clone();
        let result = self.await?;
        if result.is_error == Some(true) {
            let message = if !result.content.is_empty() {
                result.all_text()
            } else if let Some(structured) = &result.structured_content {
                structured.to_string()
            } else {
                "Unknown error".to_owned()
            };
            return Err(Error::tool_execution_failed(name, message));
        }
        result
            .extract_as(ToolResultMode::Structured)
            .map_err(|error| {
                let message = match error {
                    ToolResultDecodeError::Extract(
                        ToolResultExtractError::MissingStructuredContent,
                    ) => "no structured content in tool result".to_owned(),
                    ToolResultDecodeError::Deserialize { message } => message,
                    other => other.to_string(),
                };
                Error::JsonParse {
                    message: format!("Failed to parse tool structured content: {message}"),
                }
            })
    }

    /// Call the tool, and return its result or the task that the server
    /// created for it.
    ///
    /// A server creates a task only when the client declares the Tasks
    /// extension, on a modern connection. The task then belongs to the caller:
    /// see [`Client::await_task`] and [`Client::cancel_task`].
    pub async fn response(self) -> Result<CallToolResponse> {
        let (client, request, deadline) = self.prepare()?;
        deadline
            .bound(client.request_with_input(request, deadline.for_requests()))
            .await
    }

    /// Build the request of the call, with the deadline of the call.
    fn prepare(self) -> Result<(&'a Client<C>, ClientRequest, CallDeadline)> {
        let deadline = CallDeadline {
            limit: self.timeout,
            tool: self.name.clone(),
        };
        let request = ClientRequest::CallTool {
            name: self.name,
            arguments: Some(self.arguments?),
            input_responses: None,
            request_state: None,
            _meta: self.meta,
        };
        Ok((self.client, request, deadline))
    }

    /// Call the tool, and wait for its task when the server creates one.
    async fn result(self) -> Result<CallToolResult> {
        let (client, request, deadline) = self.prepare()?;
        let timeout = deadline.for_requests();
        let call = async {
            let task = match client.request_with_input(request, timeout).await? {
                CallToolResponse::Result(result) => return Ok(result),
                CallToolResponse::Task(task) => task,
            };
            let mut waited = WaitedTask {
                requests: &client.requests,
                task_id: task.task_id,
                finished: false,
            };
            let outcome = client.finish_task(&waited.task_id, timeout).await?;
            waited.finished = true;
            outcome
        };
        deadline.bound(call).await
    }
}

impl<'a, C: ClientHandler + 'static> IntoFuture for ToolCall<'a, C> {
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;
    type Output = Result<CallToolResult>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.result())
    }
}

/// The deadline of a whole tool call.
struct CallDeadline {
    /// The length of the deadline; zero for a call without any deadline, and
    /// `None` for one whose requests have the default deadline.
    limit: Option<Duration>,
    /// The name of the tool.
    tool: String,
}

impl CallDeadline {
    /// Return the deadline of each request of the call: the default one, or
    /// none when the call has a deadline of its own.
    fn for_requests(&self) -> Option<Duration> {
        self.limit.map(|_| Duration::ZERO)
    }

    /// Run the call until its deadline.
    async fn bound<T>(&self, call: impl Future<Output = Result<T>>) -> Result<T> {
        match self.limit {
            Some(limit) if !limit.is_zero() => timeout(limit, call).await.unwrap_or_else(|_| {
                Err(Error::Timeout {
                    request_id: format!("tools/call {}", self.tool),
                    timeout_ms: timeout_millis(limit),
                })
            }),
            _ => call.await,
        }
    }
}

/// The task that a tool call waits for. Its caller never sees the task ID, so
/// a call that stops before the task finishes cancels it.
struct WaitedTask<'a> {
    /// The requests of the client.
    requests: &'a RequestHandler,
    /// The ID of the task.
    task_id: String,
    /// Whether the task has finished.
    finished: bool,
}

impl Drop for WaitedTask<'_> {
    fn drop(&mut self) {
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        if self.finished || !self.requests.is_connected() {
            return;
        }
        let requests = self.requests.clone();
        let request = ClientRequest::cancel_task(&self.task_id);
        runtime.spawn(async move {
            let cancelled: Result<EmptyResult> = requests.request(&request, None).await;
            if let Err(error) = cancelled {
                debug!("Failed to cancel an abandoned task: {error}");
            }
        });
    }
}

impl<C: ClientHandler + 'static> Client<C> {
    /// Send a request that may ask for client input, and drive its rounds.
    ///
    /// An input-required result goes to the client handler. The request then
    /// goes again, with a new ID, the answers, and the exact request state.
    pub(super) async fn request_with_input<T: DeserializeOwned>(
        &self,
        mut request: ClientRequest,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let mut rounds = 0;
        loop {
            let input = match self.requests.request(&request, timeout).await {
                Err(Error::InputRequired(input)) => input,
                outcome => return outcome,
            };
            // Refuse the round before anyone answers it in vain.
            if rounds == self.input_rounds {
                return Err(Error::Protocol(format!(
                    "the server asked for client input more than {rounds} times"
                )));
            }
            rounds += 1;
            let responses = if input.input_requests.is_empty() {
                None
            } else {
                Some(self.answer_requests(&input.input_requests).await?)
            };
            request.set_input(responses, input.request_state);
        }
    }

    /// Wait for the task `task_id` of a tool call to finish, and return its
    /// result. Tasks extension only.
    ///
    /// The client polls the task at the interval that the server suggests, and
    /// answers each input request with the client handler. A failed task is its
    /// JSON-RPC error, and a cancelled one is [`Error::Cancelled`].
    ///
    /// Dropping the future, or an error of the client, leaves the task
    /// running. See [`Self::cancel_task`].
    pub async fn await_task(&self, task_id: &str) -> Result<CallToolResult> {
        self.finish_task(task_id, None).await?
    }

    /// Wait for a task to finish, and return its outcome. The outer error is a
    /// failure to follow the task, which may still run.
    async fn finish_task(
        &self,
        task_id: &str,
        timeout: Option<Duration>,
    ) -> Result<Result<CallToolResult>> {
        let mut answered = HashSet::new();
        loop {
            let task: Task = self
                .requests
                .request(&ClientRequest::get_task(task_id), timeout)
                .await?;
            match task.state {
                TaskState::Completed { result } => {
                    return Ok(serde_json::from_value(Value::Object(result)).map_err(Error::from));
                }
                TaskState::Failed { error } => {
                    return Ok(Err(error_from_response("tools/call", error)));
                }
                TaskState::Cancelled => {
                    return Ok(Err(Error::Cancelled {
                        request_id: task_id.to_owned(),
                    }));
                }
                TaskState::InputRequired { mut input_requests } => {
                    // Each key names one request over the task's life, so a
                    // key seen before is already answered.
                    input_requests.0.retain(|key, _| !answered.contains(key));
                    if !input_requests.is_empty() {
                        answered.extend(input_requests.0.keys().cloned());
                        let responses = self.answer_requests(&input_requests).await?;
                        let _: EmptyResult = self
                            .requests
                            .request(&ClientRequest::update_task(task_id, responses), timeout)
                            .await?;
                        continue;
                    }
                }
                TaskState::Working => {}
            }
            let interval = task.poll_interval_ms.unwrap_or(DEFAULT_POLL_INTERVAL_MS);
            sleep(Duration::from_millis(interval.max(MIN_POLL_INTERVAL_MS))).await;
        }
    }
}
