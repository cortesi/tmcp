//! An in-memory store for the tasks of the Tasks extension.
//!
//! A tool that runs for a long time answers with a task: it hands its work
//! to [`TaskStore::spawn`], which creates the task, runs the work in the
//! background, and returns the task handle for the response. A server names
//! its store in [`ServerHandler::tasks`](crate::ServerHandler::tasks), which
//! declares the extension and serves `tasks/get`, `tasks/update`, and
//! `tasks/cancel` from it.

use std::{
    collections::HashMap,
    future::{Future, pending},
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use chrono::{SecondsFormat, Utc};
use futures::FutureExt;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::{
    sync::oneshot,
    time::{Instant, sleep_until},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::debug;

use crate::{
    Error, RequestPrincipal, Result, ServerCtx,
    connection::invalid_params_as_result,
    jsonrpc::error_object,
    schema::{
        CallToolResult, ClientCapabilities, CreateMessageParams, CreateMessageResult,
        ElicitRequestParams, ElicitResult, Era, InputRequest, InputRequests, InputResponses,
        ListRootsResult, ServerNotification, Task, TaskState,
    },
};

/// How long the store keeps a task after its creation, by default.
const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);
/// The most tasks that the store keeps for one principal.
const MAX_TASKS: usize = 1024;
/// The poll interval that the store suggests, by default.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// An in-memory store of tasks. Clones share the tasks.
///
/// The store owns the work of its tasks: the work stops when the client
/// cancels the task, when the time to live of the task ends, and when the
/// last clone of the store is dropped. Only the principal that created a task
/// can reach it.
///
/// The store keeps at most 1024 tasks for each principal. A new task then
/// takes the place of the one that finished first, and the store refuses it
/// when all of them still run. The clients of a server without authentication
/// count as one principal.
#[derive(Clone)]
pub struct TaskStore {
    /// The tasks.
    tasks: Arc<Tasks>,
    /// How long after its creation the store keeps a task; `None` keeps it
    /// for the life of the store.
    ttl: Option<Duration>,
    /// The poll interval that the store suggests.
    poll_interval: Duration,
}

/// The tasks of a store, by ID.
#[derive(Default)]
struct Tasks(Mutex<HashMap<String, Entry>>);

/// Receives the changes of tasks for a subscription.
type Sink = dyn Fn(&ServerNotification) + Send + Sync;

/// The sink of a subscription that follows tasks. The subscription owns it.
pub type Follower = Arc<Sink>;

/// One stored task.
struct Entry {
    /// The task as `tasks/get` returns it.
    task: Task,
    /// The principal that created the task, which alone may reach it.
    principal: Option<String>,
    /// Stops the work of the task when it is dropped.
    work: Option<DropGuard>,
    /// Where the answer to each outstanding input request goes. The keys are
    /// those of the input requests in the state of the task.
    replies: HashMap<String, oneshot::Sender<Value>>,
    /// How many input requests the task has made. It numbers their keys, so
    /// a key is unique over the life of the task.
    asked: u64,
    /// The subscriptions that follow the task.
    followers: Vec<Weak<Sink>>,
    /// Tells the runner of the task that the store forgot it.
    _kept: DropGuard,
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
            tasks: Arc::default(),
            ttl: Some(DEFAULT_TTL),
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }

    /// Keep each new task for `ttl` after its creation, or for the life of
    /// the store when `ttl` is `None`.
    ///
    /// The time to live bounds the work too. A task that still runs at its
    /// end fails, its work is dropped, and the store forgets the task.
    pub fn with_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.ttl = ttl;
        self
    }

    /// Suggest to clients that they poll each new task at `interval`.
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Run `work` as a task of the request of `ctx`, and return the task
    /// handle that answers the request.
    ///
    /// The task exists before this returns, so a `tasks/get` for it succeeds
    /// at once. The work runs in the background, and its outcome is the
    /// outcome that the tool would have without a task: a result completes
    /// the task, [`Error::InvalidParams`] completes it with a tool error, and
    /// any other error or a panic fails it. Work that returns a
    /// [`ToolResult`](crate::ToolResult) converts its error with
    /// `CallToolResult::try_from`.
    ///
    /// Cancellation drops the work at its current `await`: the work does not
    /// see it, so its cleanup belongs in a [`Drop`] implementation. The work
    /// asks the client for input through its [`TaskHandle`]. The input
    /// methods of `ctx` work only until the tool returns.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingClientCapability`] for a request that cannot
    /// receive a task: see [`ServerCtx::accepts_tasks`]. Returns
    /// [`Error::InternalError`] when too many tasks of the principal run.
    pub fn spawn<F, Fut>(&self, ctx: &ServerCtx, work: F) -> Result<Task>
    where
        F: FnOnce(TaskHandle) -> Fut + Send + 'static,
        Fut: Future<Output = Result<CallToolResult>> + Send + 'static,
    {
        if !ctx.accepts_tasks() {
            return Err(missing_tasks_extension());
        }
        let id = task_id();
        let now = timestamp();
        let mut task = Task::new(id.clone(), TaskState::Working, now.clone(), now);
        task.ttl_ms = self.ttl.map(millis);
        task.poll_interval_ms = Some(millis(self.poll_interval));
        let forgotten = CancellationToken::new();
        let stop = forgotten.child_token();
        self.tasks.insert(Entry {
            task: task.clone(),
            principal: principal(ctx),
            work: Some(stop.clone().drop_guard()),
            replies: HashMap::new(),
            asked: 0,
            followers: Vec::new(),
            _kept: forgotten.clone().drop_guard(),
        })?;
        let handle = TaskHandle {
            tasks: Arc::downgrade(&self.tasks),
            id,
            capabilities: ctx.client_capabilities().cloned().unwrap_or_default(),
        };
        // A time to live past the end of the clock is no limit.
        let expiry = self.ttl.and_then(|ttl| Instant::now().checked_add(ttl));
        tokio::spawn(run(handle, work, stop, forgotten, expiry));
        Ok(task)
    }

    /// Return the state of a task, for `tasks/get`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidParams`] for an unknown task, or one that
    /// another principal created.
    pub fn get(&self, ctx: &ServerCtx, task_id: &str) -> Result<Task> {
        self.tasks
            .authorized(ctx, task_id, |entry| entry.task.clone())
    }

    /// Answer the outstanding input requests of a task, for `tasks/update`.
    /// Answers to keys that are not outstanding are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidParams`] for an unknown task, or one that
    /// another principal created.
    pub fn update(&self, ctx: &ServerCtx, task_id: &str, responses: InputResponses) -> Result<()> {
        self.tasks.authorized(ctx, task_id, |entry| {
            let mut changed = false;
            for (key, answer) in responses.0 {
                if let Some(reply) = entry.close_ask(&key) {
                    drop(reply.send(answer));
                    changed = true;
                }
            }
            if changed {
                entry.announce();
            }
        })
    }

    /// Cancel a task and drop its work, for `tasks/cancel`. A task that has
    /// finished keeps its status.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidParams`] for an unknown task, or one that
    /// another principal created.
    pub fn cancel(&self, ctx: &ServerCtx, task_id: &str) -> Result<()> {
        self.tasks
            .authorized(ctx, task_id, |entry| entry.finish(TaskState::Cancelled))
    }

    /// Send each change of the tasks `task_ids` to `sink`, for as long as
    /// the caller keeps `sink`.
    ///
    /// The store skips each task that is unknown or that another principal
    /// than that of `ctx` created. A task that is no longer `working` may
    /// have changed before the client followed it, so `sink` receives its
    /// state at once. The store is locked while `sink` runs: it must not
    /// block or call the store.
    pub(crate) fn follow(&self, ctx: &ServerCtx, task_ids: &[String], sink: &Follower) {
        for task_id in task_ids {
            let followed = self.tasks.authorized(ctx, task_id, |entry| {
                entry
                    .followers
                    .retain(|follower| follower.strong_count() > 0);
                entry.followers.push(Arc::downgrade(sink));
                if !matches!(entry.task.state, TaskState::Working) {
                    sink(&ServerNotification::task_status(entry.task.clone()));
                }
            });
            if let Err(error) = followed {
                debug!("a subscription does not follow a task: {error}");
            }
        }
    }
}

/// Run the work of the task of `handle` until it ends, `stop` stops it, or
/// `expiry` comes, and forget the task at `expiry`, unless the store has
/// `forgotten` it before.
///
/// It keeps no strong reference to the store, so the work also stops when the
/// store goes away.
async fn run<F, Fut>(
    handle: TaskHandle,
    work: F,
    stop: CancellationToken,
    forgotten: CancellationToken,
    expiry: Option<Instant>,
) where
    F: FnOnce(TaskHandle) -> Fut,
    Fut: Future<Output = Result<CallToolResult>>,
{
    let tasks = Weak::clone(&handle.tasks);
    let id = handle.id.clone();
    let expired = async || match expiry {
        Some(expiry) => sleep_until(expiry).await,
        None => pending().await,
    };
    let outcome = {
        let running = AssertUnwindSafe(async move { work(handle).await }).catch_unwind();
        tokio::select! {
            biased;
            () = stop.cancelled() => None,
            outcome = running => Some(outcome.unwrap_or_else(|_| {
                Err(Error::InternalError("the task panicked".to_owned()))
            })),
            () = expired() => Some(Err(Error::InternalError("the task expired".to_owned()))),
        }
    };
    if let Some(outcome) = outcome
        && let Some(tasks) = tasks.upgrade()
        && let Some(entry) = tasks.lock().get_mut(&id)
    {
        entry.finish_work(outcome);
    }
    tokio::select! {
        () = forgotten.cancelled() => {}
        () = expired() => {
            if let Some(tasks) = tasks.upgrade() {
                tasks.lock().remove(&id);
            }
        }
    }
}

impl Tasks {
    /// Lock the tasks.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().expect("the task store is not poisoned")
    }

    /// Add a task, in place of the first finished one when its principal has
    /// too many.
    fn insert(&self, entry: Entry) -> Result<()> {
        let mut tasks = self.lock();
        let of_principal = |other: &&Entry| other.principal == entry.principal;
        if tasks.values().filter(of_principal).count() >= MAX_TASKS {
            let finished = tasks
                .values()
                .filter(of_principal)
                .filter(|other| other.task.status().is_terminal())
                .min_by(|a, b| a.task.last_updated_at.cmp(&b.task.last_updated_at))
                .map(|other| other.task.task_id.clone())
                .ok_or_else(|| Error::InternalError("too many tasks run".to_owned()))?;
            tasks.remove(&finished);
        }
        tasks.insert(entry.task.task_id.clone(), entry);
        Ok(())
    }

    /// Apply `action` to the task `task_id`, if the principal of `ctx` may
    /// reach it.
    fn authorized<T>(
        &self,
        ctx: &ServerCtx,
        task_id: &str,
        action: impl FnOnce(&mut Entry) -> T,
    ) -> Result<T> {
        self.lock()
            .get_mut(task_id)
            .filter(|entry| entry.principal == principal(ctx))
            .map(action)
            .ok_or_else(|| unknown_task(task_id))
    }
}

impl Entry {
    /// Record the outcome of the work.
    fn finish_work(&mut self, outcome: Result<CallToolResult>) {
        if self.task.status().is_terminal() {
            return;
        }
        let state = invalid_params_as_result(outcome)
            .and_then(TaskState::completed)
            .unwrap_or_else(|error| {
                self.task.status_message = Some(error.to_string());
                TaskState::Failed {
                    error: error_object(Era::Modern, &error),
                }
            });
        self.finish(state);
    }

    /// Move the task to the final `state`, unless it is final already, and
    /// stop its work.
    fn finish(&mut self, state: TaskState) {
        if self.task.status().is_terminal() {
            return;
        }
        self.work = None;
        self.replies.clear();
        self.task.state = state;
        self.announce();
    }

    /// Add an input request, whose answer goes to `reply`, and return its
    /// key.
    fn open_ask(&mut self, request: InputRequest, reply: oneshot::Sender<Value>) -> String {
        self.asked += 1;
        let key = format!("input-{}", self.asked);
        self.replies.insert(key.clone(), reply);
        if let TaskState::InputRequired { input_requests } = &mut self.task.state {
            input_requests.insert(key.clone(), request);
        } else {
            let mut input_requests = InputRequests::default();
            input_requests.insert(key.clone(), request);
            self.task.state = TaskState::InputRequired { input_requests };
        }
        self.announce();
        key
    }

    /// Remove the input request `key`, and return where its answer goes, or
    /// `None` when it is not outstanding. The caller announces the change.
    fn close_ask(&mut self, key: &str) -> Option<oneshot::Sender<Value>> {
        let reply = self.replies.remove(key)?;
        if let TaskState::InputRequired { input_requests } = &mut self.task.state {
            input_requests.0.remove(key);
            if input_requests.is_empty() {
                self.task.state = TaskState::Working;
            }
        }
        Some(reply)
    }

    /// Stamp the task as changed now, and send its state to its followers.
    fn announce(&mut self) {
        self.task.last_updated_at = timestamp();
        let notification = ServerNotification::task_status(self.task.clone());
        self.followers.retain(|follower| {
            let follower = follower.upgrade();
            if let Some(follower) = &follower {
                follower(&notification);
            }
            follower.is_some()
        });
    }
}

/// The handle that the work of a task uses to report on it, and to ask the
/// client for input.
///
/// The task is `input_required` while at least one ask waits for its answer.
/// Asks may run at the same time. An ask has no deadline of its own: dropping
/// it, for example with [`tokio::time::timeout`], withdraws its request. An
/// ask fails with [`Error::MissingClientCapability`] when the client did not
/// declare what it needs, and with [`Error::Cancelled`] once the task has
/// ended.
pub struct TaskHandle {
    /// The tasks of the store.
    tasks: Weak<Tasks>,
    /// The ID of the task.
    id: String,
    /// The capabilities that the client declared when it created the task.
    capabilities: ClientCapabilities,
}

impl TaskHandle {
    /// Return the ID of the task.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Set the human-readable message about the current status. A task that
    /// has ended keeps its message.
    pub fn set_status_message(&self, message: impl Into<String>) {
        self.live(|entry| {
            entry.task.status_message = Some(message.into());
            entry.announce();
        });
    }

    /// Ask the client for user input.
    pub async fn elicit(&self, params: ElicitRequestParams) -> Result<ElicitResult> {
        self.ask(InputRequest::Elicit(Box::new(params))).await
    }

    /// Ask the client to sample a model.
    pub async fn create_message(&self, params: CreateMessageParams) -> Result<CreateMessageResult> {
        self.ask(InputRequest::CreateMessage(Box::new(params)))
            .await
    }

    /// Ask for the filesystem roots of the client.
    pub async fn list_roots(&self) -> Result<ListRootsResult> {
        self.ask(InputRequest::ListRoots(None)).await
    }

    /// Ask the client for input, and wait for the answer.
    async fn ask<T: DeserializeOwned>(&self, request: InputRequest) -> Result<T> {
        let method = request.method();
        if let Some(missing) = self.capabilities.missing(&request.required_capabilities()) {
            return Err(Error::MissingClientCapability(Box::new(missing)));
        }
        let ended = || Error::Cancelled {
            request_id: self.id.clone(),
        };
        let (reply, answer) = oneshot::channel();
        let key = self
            .live(|entry| entry.open_ask(request, reply))
            .ok_or_else(ended)?;
        let _ask = Ask { task: self, key };
        let answer = answer.await.map_err(|_| ended())?;
        serde_json::from_value(answer)
            .map_err(|error| Error::InputRejected(format!("the answer to {method}: {error}")))
    }

    /// Apply `action` to the task, or return `None` when it has ended.
    fn live<T>(&self, action: impl FnOnce(&mut Entry) -> T) -> Option<T> {
        let tasks = self.tasks.upgrade()?;
        let mut entries = tasks.lock();
        entries
            .get_mut(&self.id)
            .filter(|entry| !entry.task.status().is_terminal())
            .map(action)
    }
}

/// An ask that waits for its answer. Dropping it withdraws the request.
struct Ask<'a> {
    /// The task that asks.
    task: &'a TaskHandle,
    /// The key of the request.
    key: String,
}

impl Drop for Ask<'_> {
    fn drop(&mut self) {
        self.task.live(|entry| {
            if entry.close_ask(&self.key).is_some() {
                entry.announce();
            }
        });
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

/// Return the error for a task that does not exist, or that the caller may
/// not reach.
pub fn unknown_task(task_id: &str) -> Error {
    Error::InvalidParams(format!("unknown task {task_id}"))
}

/// Return the `-32021` error that names the Tasks extension, for a request
/// that cannot receive a task.
pub fn missing_tasks_extension() -> Error {
    Error::MissingClientCapability(Box::new(ClientCapabilities::default().with_tasks()))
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
    use std::slice;

    use http::Extensions;
    use serde_json::json;
    use tokio::{
        sync::mpsc,
        time::{sleep, timeout},
    };

    use super::*;
    use crate::{
        RequestContext,
        schema::{
            ElicitSchema, INTERNAL_ERROR, MISSING_REQUIRED_CLIENT_CAPABILITY, ProtocolVersion,
            TaskStatus,
        },
        testutils::TestServerContext,
    };

    /// Return the context of a modern request from `principal`, whose client
    /// accepts tasks and declares `capabilities`.
    fn request_with(principal: &str, capabilities: ClientCapabilities) -> ServerCtx {
        let mut extensions = Extensions::new();
        extensions.insert(RequestPrincipal(principal.to_owned()));
        TestServerContext::new()
            .ctx()
            .with_extensions(extensions)
            .with_request_context(RequestContext::modern(
                ProtocolVersion::V2026_07_28,
                capabilities.with_tasks(),
            ))
    }

    /// Return the context of a modern request from `principal`, whose client
    /// accepts tasks and answers elicitation.
    fn request(principal: &str) -> ServerCtx {
        request_with(principal, ClientCapabilities::default().with_elicitation())
    }

    /// Return a sink for [`TaskStore::follow`], and the tasks that it
    /// receives.
    fn sink() -> (Follower, mpsc::UnboundedReceiver<Task>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let sink: Follower = Arc::new(move |notification| {
            let ServerNotification::TaskStatus { params } = notification else {
                panic!("not a task status: {notification:?}");
            };
            sender.send(params.clone()).ok();
        });
        (sink, receiver)
    }

    /// Return a form that asks for a name.
    fn form() -> ElicitRequestParams {
        ElicitRequestParams::form("name?", ElicitSchema::new())
    }

    /// Return the outstanding input requests of a task.
    fn outstanding(store: &TaskStore, ctx: &ServerCtx, id: &str) -> Vec<String> {
        match store.get(ctx, id).expect("get").state {
            TaskState::InputRequired { input_requests } => input_requests.0.into_keys().collect(),
            state => panic!("the task waits for no input: {state:?}"),
        }
    }

    /// Return an answer that accepts each of `keys`.
    fn accept(keys: &[&str]) -> InputResponses {
        let answer = |key: &&str| ((*key).to_owned(), json!({"action": "accept"}));
        InputResponses(keys.iter().map(answer).collect())
    }

    /// Follow a task until it has `status`, and return it.
    async fn until(changes: &mut mpsc::UnboundedReceiver<Task>, status: TaskStatus) -> Task {
        loop {
            let task = changes.recv().await.expect("a change of the task");
            if task.status() == status {
                return task;
            }
        }
    }

    #[tokio::test]
    async fn only_the_creating_principal_reaches_a_task() {
        let store = TaskStore::new();
        let alice = request("alice");
        let created = store
            .spawn(&alice, |_task| async { Ok(CallToolResult::new()) })
            .expect("spawn");
        let id = created.task_id;
        assert_ne!(task_id(), task_id());
        assert!(store.get(&alice, &id).is_ok());

        let mallory = request("mallory");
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
        let (sink, mut changes) = sink();
        store.follow(&mallory, &[id.clone(), "unknown".to_owned()], &sink);
        store.cancel(&alice, &id).expect("cancel");
        assert!(changes.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn the_time_to_live_ends_the_work_and_the_task_without_a_poll() {
        let store = TaskStore::new().with_ttl(Some(Duration::from_secs(5)));
        let ctx = request("alice");
        let (dropped, mut work_dropped) = mpsc::channel::<()>(1);
        let endless = store
            .spawn(&ctx, |_task| async move {
                let _dropped = dropped;
                pending().await
            })
            .expect("spawn");
        assert_eq!(endless.ttl_ms, Some(5000));
        let quick = store
            .spawn(&ctx, |_task| async { Ok(CallToolResult::new()) })
            .expect("spawn");
        let (sink, mut changes) = sink();
        store.follow(&ctx, slice::from_ref(&endless.task_id), &sink);

        sleep(Duration::from_secs(4)).await;
        assert_eq!(
            store.get(&ctx, &quick.task_id).expect("get").status(),
            TaskStatus::Completed
        );
        sleep(Duration::from_secs(2)).await;
        assert!(store.tasks.lock().is_empty());
        assert_eq!(work_dropped.recv().await, None);
        assert_eq!(
            changes.recv().await.expect("the last state").status(),
            TaskStatus::Failed
        );
    }

    #[tokio::test]
    async fn a_principal_has_a_bounded_number_of_tasks() {
        let store = TaskStore::new();
        let (greedy, other) = (request("greedy"), request("other"));
        let spawn = |ctx| store.spawn(ctx, |_task| pending());
        let ids: Vec<_> = (0..MAX_TASKS)
            .map(|_| spawn(&greedy).expect("a free place").task_id)
            .collect();
        assert!(matches!(spawn(&greedy), Err(Error::InternalError(_))));
        spawn(&other).expect("a place of its own");

        // A finished task gives its place to the next one.
        store.cancel(&greedy, &ids[1]).expect("cancel");
        spawn(&greedy).expect("the place of the finished task");
        assert!(store.get(&greedy, &ids[1]).is_err());
        assert!(store.get(&greedy, &ids[0]).is_ok());
        assert!(spawn(&greedy).is_err());
    }

    #[tokio::test]
    async fn the_work_stops_with_a_cancellation_and_with_the_store() {
        let ctx = request("alice");
        for cancel in [true, false] {
            let store = TaskStore::new().with_ttl(None);
            let (dropped, mut work_dropped) = mpsc::channel::<()>(1);
            let task = store
                .spawn(&ctx, |_task| async move {
                    let _dropped = dropped;
                    pending().await
                })
                .expect("spawn");
            assert_eq!(task.ttl_ms, None);
            if cancel {
                store.cancel(&ctx, &task.task_id).expect("cancel");
                let task = store.get(&ctx, &task.task_id).expect("get");
                assert_eq!(task.status(), TaskStatus::Cancelled);
            } else {
                drop(store);
            }
            assert_eq!(work_dropped.recv().await, None);
        }
    }

    #[tokio::test]
    async fn a_panic_fails_the_task() {
        let store = TaskStore::new();
        let ctx = request("alice");
        let tasks = [
            store.spawn(&ctx, |_task| async { panic!("in the work") }),
            store.spawn(&ctx, |task| {
                assert!(task.id().is_empty(), "before the work");
                pending()
            }),
        ];
        for task in tasks {
            let (sink, mut changes) = sink();
            store.follow(&ctx, &[task.expect("spawn").task_id], &sink);
            let failed = until(&mut changes, TaskStatus::Failed).await;
            let TaskState::Failed { error } = failed.state else {
                unreachable!("the status is failed")
            };
            assert_eq!(error.code, INTERNAL_ERROR);
            assert_eq!(
                failed.status_message.as_deref(),
                Some("Internal error: the task panicked")
            );
        }
    }

    #[tokio::test]
    async fn concurrent_asks_each_get_their_answer() {
        let store = TaskStore::new();
        let ctx = request("alice");
        let task = store
            .spawn(&ctx, |task| async move {
                let (first, second) = tokio::join!(task.elicit(form()), task.elicit(form()));
                first?;
                second?;
                task.elicit(form()).await?;
                Ok(CallToolResult::new())
            })
            .expect("spawn");
        let id = task.task_id.as_str();
        let (sink, mut changes) = sink();
        store.follow(&ctx, &[id.to_owned()], &sink);
        until(&mut changes, TaskStatus::InputRequired).await;
        until(&mut changes, TaskStatus::InputRequired).await;
        assert_eq!(outstanding(&store, &ctx, id), ["input-1", "input-2"]);

        // An answer to a key that is not outstanding changes nothing.
        store
            .update(&ctx, id, accept(&["input-9", "input-2"]))
            .expect("update");
        assert_eq!(outstanding(&store, &ctx, id), ["input-1"]);
        store
            .update(&ctx, id, accept(&["input-1"]))
            .expect("update");
        until(&mut changes, TaskStatus::Working).await;

        until(&mut changes, TaskStatus::InputRequired).await;
        assert_eq!(outstanding(&store, &ctx, id), ["input-3"]);
        store
            .update(&ctx, id, accept(&["input-3"]))
            .expect("update");
        until(&mut changes, TaskStatus::Completed).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_ask_withdraws_its_request() {
        let store = TaskStore::new();
        let ctx = request("alice");
        let task = store
            .spawn(&ctx, |task| async move {
                timeout(Duration::from_secs(1), task.elicit(form()))
                    .await
                    .expect_err("no answer comes");
                pending().await
            })
            .expect("spawn");
        let (sink, mut changes) = sink();
        store.follow(&ctx, &[task.task_id], &sink);
        until(&mut changes, TaskStatus::InputRequired).await;
        until(&mut changes, TaskStatus::Working).await;
    }

    #[tokio::test]
    async fn a_handle_that_outlives_its_task_changes_nothing() {
        let store = TaskStore::new();
        let ctx = request("alice");
        let (handles, mut handle) = mpsc::unbounded_channel();
        let task = store
            .spawn(&ctx, |task| async move {
                task.set_status_message("done");
                handles.send(task).ok();
                Ok(CallToolResult::new())
            })
            .expect("spawn");
        let handle = handle.recv().await.expect("the handle");
        let (sink, mut changes) = sink();
        store.follow(&ctx, slice::from_ref(&task.task_id), &sink);
        until(&mut changes, TaskStatus::Completed).await;

        let answer = handle.elicit(form()).await;
        assert!(matches!(answer, Err(Error::Cancelled { .. })), "{answer:?}");
        handle.set_status_message("late");
        let task = store.get(&ctx, &task.task_id).expect("get");
        assert_eq!(task.status(), TaskStatus::Completed);
        assert_eq!(task.status_message.as_deref(), Some("done"));
        assert!(changes.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_ask_needs_the_capability_of_the_client() {
        let store = TaskStore::new();
        let ctx = request_with("alice", ClientCapabilities::default());
        let task = store
            .spawn(&ctx, |task| async move {
                task.elicit(form()).await?;
                Ok(CallToolResult::new())
            })
            .expect("spawn");
        let (sink, mut changes) = sink();
        store.follow(&ctx, &[task.task_id], &sink);
        let failed = changes.recv().await.expect("the first change");
        let TaskState::Failed { error } = failed.state else {
            panic!("the task asked anyway: {failed:?}");
        };
        assert_eq!(error.code, MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert!(error.data.expect("data")["requiredCapabilities"]["elicitation"].is_object());
    }

    #[tokio::test]
    async fn every_connection_of_the_principal_can_follow_a_task() {
        let store = TaskStore::new();
        let creator = request("alice");
        let tasks = [(); 2].map(|()| {
            store
                .spawn(&creator, |_task| pending())
                .expect("spawn")
                .task_id
        });
        drop(creator);

        let reconnected = request("alice");
        store.cancel(&reconnected, &tasks[0]).expect("cancel");
        let (sink, mut changes) = sink();
        store.follow(&reconnected, &tasks, &sink);
        // The first task ended before the client followed it.
        let ended = changes.try_recv().expect("the state of the first task");
        assert_eq!(ended.task_id, tasks[0]);
        assert!(changes.try_recv().is_err());

        // The end of one subscription leaves the others.
        let other = self::sink();
        store.follow(&reconnected, &tasks, &other.0);
        drop(other.0);
        store.cancel(&reconnected, &tasks[1]).expect("cancel");
        let ended = changes.try_recv().expect("the change of the second task");
        assert_eq!(ended.status(), TaskStatus::Cancelled);
        assert!(store.tasks.lock()[&tasks[1]].followers.len() == 1);
    }
}
