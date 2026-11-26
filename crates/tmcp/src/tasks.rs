//! An in-memory store for the tasks of the Tasks extension.
//!
//! A tool that runs for a long time answers with a task: it hands its work
//! to [`TaskStore::spawn`], which creates the task, starts the work in the
//! background, and returns the task handle for the response. The server's
//! `tasks/get`, `tasks/update`, and `tasks/cancel` methods delegate to the
//! store, which checks that each request comes from the principal that
//! created the task.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::{sync::oneshot, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    Error, RequestPrincipal, Result, ServerCtx,
    jsonrpc::error_object,
    schema::{
        ClientCapabilities, CreateTaskResult, DetailedTask, Era, InputRequests, InputResponses,
        ServerNotification, TASKS_EXTENSION, Task, TaskStatus,
    },
};

/// How long the store keeps a task after its creation, by default.
const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);
/// The poll interval that the store suggests, by default.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// An in-memory store of tasks. Clones share the store.
#[derive(Clone)]
pub struct TaskStore {
    /// The shared state of the store.
    inner: Arc<Inner>,
}

/// The shared state of a task store.
struct Inner {
    /// The tasks, by ID.
    tasks: Mutex<HashMap<String, Entry>>,
    /// How long after its creation the store keeps a task; `None` keeps it
    /// for the life of the store.
    ttl: Option<Duration>,
    /// The poll interval that the store suggests.
    poll_interval: Duration,
}

/// One stored task.
struct Entry {
    /// The state that `tasks/get` returns.
    state: DetailedTask,
    /// The principal that created the task, which alone may reach it.
    principal: Option<String>,
    /// When the task was created, for its expiry.
    created: Instant,
    /// Cancels the work of the task.
    cancel: CancellationToken,
    /// The input requests that the work waits for.
    waiting: Option<Waiting>,
    /// How many rounds of input requests the task has made. The round
    /// prefixes each wire key, so a key is unique over the task's life.
    rounds: u64,
    /// The context that announces each change of status.
    notifier: ServerCtx,
}

/// The outstanding input requests of a task, and where their answers go.
struct Waiting {
    /// The key that the work used for each outstanding wire key.
    keys: HashMap<String, String>,
    /// The answers so far, by the work's keys.
    answers: InputResponses,
    /// Wakes the work with all the answers.
    sender: oneshot::Sender<InputResponses>,
}

impl Default for TaskStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskStore {
    /// Create a store that keeps each task for an hour and suggests polling
    /// each second.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                tasks: Mutex::new(HashMap::new()),
                ttl: Some(DEFAULT_TTL),
                poll_interval: DEFAULT_POLL_INTERVAL,
            }),
        }
    }

    /// Return a store that keeps each task for `ttl` after its creation, or
    /// for the life of the store when `ttl` is `None`.
    pub fn with_ttl(self, ttl: Option<Duration>) -> Self {
        self.reconfigure(|inner| inner.ttl = ttl)
    }

    /// Return a store that suggests polling at `interval`.
    pub fn with_poll_interval(self, interval: Duration) -> Self {
        self.reconfigure(|inner| inner.poll_interval = interval)
    }

    /// Return a new store with a changed configuration.
    fn reconfigure(self, change: impl FnOnce(&mut Inner)) -> Self {
        let mut inner = Inner {
            tasks: Mutex::new(HashMap::new()),
            ttl: self.inner.ttl,
            poll_interval: self.inner.poll_interval,
        };
        change(&mut inner);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Run `work` as a task of the request of `ctx`, and return the task
    /// handle that answers the request.
    ///
    /// The task exists before this returns, so a `tasks/get` for it succeeds
    /// at once. The work runs in the background: its result completes the
    /// task, its error fails the task, and a cancellation drops it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingClientCapability`] for a request that cannot
    /// receive a task: see [`ServerCtx::accepts_tasks`].
    pub fn spawn<T, F, Fut>(&self, ctx: &ServerCtx, work: F) -> Result<CreateTaskResult>
    where
        T: Serialize,
        F: FnOnce(TaskHandle) -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        if !ctx.accepts_tasks() {
            return Err(missing_tasks_extension());
        }
        let id = task_id();
        let now = timestamp();
        let task = Task {
            task_id: id.clone(),
            status: TaskStatus::Working,
            status_message: None,
            created_at: now.clone(),
            last_updated_at: now,
            ttl_ms: self.inner.ttl.map(millis),
            poll_interval_ms: Some(millis(self.inner.poll_interval)),
        };
        let cancel = CancellationToken::new();
        self.inner.lock().insert(
            id.clone(),
            Entry {
                state: DetailedTask::new(task.clone()),
                principal: principal(ctx),
                created: Instant::now(),
                cancel: cancel.clone(),
                waiting: None,
                rounds: 0,
                notifier: ctx.clone(),
            },
        );
        let handle = TaskHandle {
            inner: Arc::clone(&self.inner),
            id: id.clone(),
            cancel: cancel.clone(),
        };
        let running = work(handle);
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            // A cancelled task ends cancelled, even when its work returns
            // once it sees the cancellation.
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                outcome = running => Some(outcome.and_then(|value| {
                    serde_json::to_value(value).map_err(Error::from)
                })),
            };
            inner.finish(&id, outcome);
        });
        Ok(CreateTaskResult::new(task))
    }

    /// Return the state of a task, for `tasks/get`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidParams`] for an unknown task, or one that
    /// another principal created.
    pub fn get(&self, ctx: &ServerCtx, task_id: &str) -> Result<DetailedTask> {
        let mut tasks = self.inner.lock();
        Ok(self.inner.entry(&mut tasks, ctx, task_id)?.state.clone())
    }

    /// Answer the outstanding input requests of a task, for `tasks/update`.
    /// Answers to keys that are not outstanding are ignored. The work
    /// resumes when every outstanding request has its answer.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidParams`] for an unknown task, or one that
    /// another principal created.
    pub fn update(&self, ctx: &ServerCtx, task_id: &str, responses: InputResponses) -> Result<()> {
        let mut tasks = self.inner.lock();
        let entry = self.inner.entry(&mut tasks, ctx, task_id)?;
        let Some(waiting) = &mut entry.waiting else {
            return Ok(());
        };
        let outstanding = entry
            .state
            .input_requests
            .get_or_insert_with(Default::default);
        for (wire_key, answer) in responses.0 {
            if let Some(key) = waiting.keys.remove(&wire_key) {
                outstanding.0.remove(&wire_key);
                waiting.answers.0.insert(key, answer);
            }
        }
        if waiting.keys.is_empty()
            && let Some(waiting) = entry.waiting.take()
        {
            if waiting.sender.send(waiting.answers).is_err() {
                debug!("task {task_id} stopped before its answers arrived");
            }
            entry.state.input_requests = None;
            entry.set_status(TaskStatus::Working);
        }
        Ok(())
    }

    /// Ask to cancel a task, for `tasks/cancel`. Cancellation is
    /// cooperative and eventually consistent: a task that has finished keeps
    /// its status.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidParams`] for an unknown task, or one that
    /// another principal created.
    pub fn cancel(&self, ctx: &ServerCtx, task_id: &str) -> Result<()> {
        let mut tasks = self.inner.lock();
        self.inner.entry(&mut tasks, ctx, task_id)?.cancel.cancel();
        Ok(())
    }
}

impl Inner {
    /// Lock the tasks.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.tasks.lock().expect("the task store is not poisoned")
    }

    /// Return the task `task_id` for the request of `ctx`, after removing
    /// the expired tasks.
    fn entry<'a>(
        &self,
        tasks: &'a mut HashMap<String, Entry>,
        ctx: &ServerCtx,
        task_id: &str,
    ) -> Result<&'a mut Entry> {
        if let Some(ttl) = self.ttl {
            tasks.retain(|_, entry| entry.created.elapsed() < ttl);
        }
        tasks
            .get_mut(task_id)
            .filter(|entry| entry.principal == principal(ctx))
            .ok_or_else(|| Error::InvalidParams(format!("unknown task {task_id}")))
    }

    /// Record the end of the work of a task: its result, its error, or its
    /// cancellation when `outcome` is `None`.
    fn finish(&self, task_id: &str, outcome: Option<Result<Value>>) {
        let mut tasks = self.lock();
        let Some(entry) = tasks.get_mut(task_id) else {
            return;
        };
        entry.waiting = None;
        entry.state.input_requests = None;
        let status = match outcome {
            Some(Ok(Value::Object(result))) => {
                entry.state.result = Some(result);
                TaskStatus::Completed
            }
            Some(Ok(other)) => {
                let error =
                    Error::InternalError(format!("a task result is not an object: {other}"));
                entry.state.error = Some(error_object(Era::Modern, &error));
                TaskStatus::Failed
            }
            Some(Err(error)) => {
                entry.state.task.status_message = Some(error.to_string());
                entry.state.error = Some(error_object(Era::Modern, &error));
                TaskStatus::Failed
            }
            None => TaskStatus::Cancelled,
        };
        entry.set_status(status);
    }
}

impl Entry {
    /// Move the task to `status`, and announce its new state to the
    /// subscriptions that follow it.
    fn set_status(&mut self, status: TaskStatus) {
        self.state.task.status = status;
        self.announce();
    }

    /// Stamp the task as changed now, and announce its state.
    fn announce(&mut self) {
        self.state.task.last_updated_at = timestamp();
        let notification = ServerNotification::task_status(self.state.clone());
        if let Err(error) = self.notifier.notify(notification) {
            debug!(
                "could not announce task {}: {error}",
                self.state.task.task_id
            );
        }
    }
}

/// The handle that the work of a task uses to report on it.
pub struct TaskHandle {
    /// The shared state of the store.
    inner: Arc<Inner>,
    /// The ID of the task.
    id: String,
    /// Cancels the work of the task.
    cancel: CancellationToken,
}

impl TaskHandle {
    /// Return the ID of the task.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Set the human-readable message about the current status.
    pub fn set_status_message(&self, message: impl Into<String>) {
        let mut tasks = self.inner.lock();
        if let Some(entry) = tasks.get_mut(&self.id) {
            entry.state.task.status_message = Some(message.into());
            entry.announce();
        }
    }

    /// Ask the client for input, and wait for its answers.
    ///
    /// The task is `input_required` until the client answers every request
    /// through `tasks/update`. The answers come back under the keys of
    /// `requests`; on the wire each key carries the round, so it is unique
    /// over the task's life.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] when the task is cancelled first.
    pub async fn ask(&self, requests: InputRequests) -> Result<InputResponses> {
        let (sender, receiver) = oneshot::channel();
        {
            let mut tasks = self.inner.lock();
            let entry = tasks
                .get_mut(&self.id)
                .ok_or_else(|| Error::InternalError(format!("task {} is gone", self.id)))?;
            entry.rounds += 1;
            let mut keys = HashMap::new();
            let mut wire = InputRequests::default();
            for (key, request) in requests.0 {
                let wire_key = format!("{}.{key}", entry.rounds);
                keys.insert(wire_key.clone(), key);
                wire.0.insert(wire_key, request);
            }
            entry.waiting = Some(Waiting {
                keys,
                answers: InputResponses::default(),
                sender,
            });
            entry.state.input_requests = Some(wire);
            entry.set_status(TaskStatus::InputRequired);
        }
        tokio::select! {
            answers = receiver => answers.map_err(|_| self.cancelled_error()),
            () = self.cancel.cancelled() => Err(self.cancelled_error()),
        }
    }

    /// Wait until the client cancels the task.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// Return the error of a cancelled task.
    fn cancelled_error(&self) -> Error {
        Error::Cancelled {
            request_id: self.id.clone(),
        }
    }
}

/// Return the principal of the request of `ctx`.
fn principal(ctx: &ServerCtx) -> Option<String> {
    ctx.extensions()
        .get::<RequestPrincipal>()
        .map(|principal| principal.0.clone())
}

/// Return a new, unguessable task ID: 128 random bits in hex.
fn task_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS provides random bytes");
    format!("{:032x}", u128::from_be_bytes(bytes))
}

/// Return the `-32021` error that names the Tasks extension, for a request
/// that cannot receive a task.
pub fn missing_tasks_extension() -> Error {
    Error::MissingClientCapability(Box::new(
        ClientCapabilities::default().with_extension(TASKS_EXTENSION, Value::Object(Map::new())),
    ))
}

/// Return the current time in ISO 8601.
fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Return a duration in whole milliseconds.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use http::Extensions;
    use serde_json::json;
    use tokio::time::advance;

    use super::*;
    use crate::{
        RequestContext,
        schema::{CallToolResult, ProtocolVersion},
        testutils::TestServerContext,
    };

    /// Return the context of a modern request that accepts tasks, from
    /// `principal`.
    fn request(base: &TestServerContext, principal: &str) -> ServerCtx {
        let mut extensions = Extensions::new();
        extensions.insert(RequestPrincipal(principal.to_owned()));
        base.ctx()
            .with_extensions(extensions)
            .with_request_context(RequestContext::modern(
                ProtocolVersion::V2026_07_28,
                ClientCapabilities::default().with_extension(TASKS_EXTENSION, json!({})),
            ))
    }

    #[tokio::test]
    async fn only_the_creating_principal_reaches_a_task() {
        let base = TestServerContext::new();
        let store = TaskStore::new();
        let alice = request(&base, "alice");
        let created = store
            .spawn(&alice, |_task| async { Ok(CallToolResult::new()) })
            .expect("spawn");
        let id = created.task.task_id;
        assert!(store.get(&alice, &id).is_ok());
        let mallory = request(&base, "mallory");
        assert!(matches!(
            store.get(&mallory, &id),
            Err(Error::InvalidParams(_))
        ));
        assert!(store.cancel(&mallory, &id).is_err());
        assert!(
            store
                .update(&mallory, &id, InputResponses::default())
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_expire_after_their_ttl() {
        let base = TestServerContext::new();
        let store = TaskStore::new().with_ttl(Some(Duration::from_secs(5)));
        let ctx = request(&base, "alice");
        let created = store
            .spawn(&ctx, |_task| async { Ok(CallToolResult::new()) })
            .expect("spawn");
        assert_eq!(created.task.ttl_ms, Some(5000));
        assert_ne!(task_id(), task_id());
        let id = created.task.task_id;
        assert!(store.get(&ctx, &id).is_ok());
        advance(Duration::from_secs(6)).await;
        assert!(store.get(&ctx, &id).is_err());
    }
}
