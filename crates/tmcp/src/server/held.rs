//! Client input on modern requests: held handlers.
//!
//! A modern server cannot send a request to its client. When a handler asks
//! for client input with `ServerCtx::elicit`, `create_message`, or
//! `list_roots`, tmcp answers the current request with an input-required
//! result, and keeps the handler running. The client fulfils the input
//! requests and retries the request with the answers and the request state.
//! The retry resumes the same handler, which continues from the ask, and its
//! result answers the retry.
//!
//! The table of a connection or an endpoint owns the task of each held
//! handler. A handler answers one request at a time: it is active while a
//! request waits for it, and parked between an input-required result and the
//! retry. It ends with its outcome, or when no retry comes in time; its asks
//! then fail, and so they do when the connection ends.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    mem,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

use serde_json::{Value, json};
use tokio::{
    sync::{Notify, oneshot},
    task::JoinSet,
    time::{Instant, sleep_until},
};

use super::{
    dispatch::caught,
    scope::Scope,
    state::{StateBinding, StateCodec},
};
use crate::{
    Error, RequestPrincipal, Result,
    schema::{InputRequest, InputRequests, InputResponses},
};

/// How long a parked handler waits past the deadline of its asks, so that a
/// late retry learns the outcome.
const RETRY_GRACE: Duration = Duration::from_secs(60);

/// How long a parked handler waits when one of its asks has no deadline, and
/// how long the state of an explicit input-required result stays valid.
pub const DEFAULT_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// The most handlers that one principal parks at once.
const MAX_PARKED: usize = 256;

/// One request for input that waits for its answer.
struct Ask {
    /// The request for input.
    request: InputRequest,
    /// Where the answer goes. It is closed when the handler stops waiting.
    reply: oneshot::Sender<Value>,
    /// When the handler stops waiting.
    deadline: Option<Instant>,
    /// Whether the input-required result of this round carried it.
    sent: bool,
}

/// The mutable state of a held handler.
struct HeldState {
    /// The asks that wait for an answer, keyed as sent.
    asks: BTreeMap<String, Ask>,
    /// The number of the next ask.
    next_ask: u64,
    /// The request that the handler answers now, or answered last.
    scope: Scope,
    /// When the handler expires, while it is parked.
    parked_until: Option<Instant>,
    /// The number of input-required results so far. Each request state names
    /// one, so it resumes the handler once.
    round: u64,
    /// The outcome of the handler, until a request takes it.
    outcome: Option<Result<Value>>,
    /// Whether the handler can get no more answers.
    closed: bool,
}

/// A handler that may ask for client input across the requests of one
/// multi round-trip exchange.
pub struct Held {
    /// The random ID of the handler in its table.
    handle: u64,
    /// The principal that the parked handler counts for.
    principal: Option<RequestPrincipal>,
    /// The state of the handler.
    state: Mutex<HeldState>,
    /// Wakes the round when an ask or the outcome arrives.
    changed: Notify,
    /// Wakes the waiters on the current request and on the expiry when the
    /// handler moves to another request, parks, or closes.
    moved: Notify,
}

/// What the request of a round is answered with.
pub enum Event {
    /// The handler finished with this outcome.
    Outcome(Result<Value>),
    /// The handler asks for input: answer with an input-required result.
    Asks(InputRequests),
}

impl Held {
    /// Lock the state of the handler.
    fn lock(&self) -> MutexGuard<'_, HeldState> {
        self.state.lock().expect("held handler lock")
    }

    /// Ask for client input until `deadline`, and return the receiver of the
    /// answer. It fails when no answer can come: the request was cancelled,
    /// or the handler expired or is done.
    pub fn ask(
        &self,
        request: InputRequest,
        deadline: Option<Instant>,
    ) -> oneshot::Receiver<Value> {
        let (reply, answer) = oneshot::channel();
        let mut state = self.lock();
        let cancelled = state.parked_until.is_none() && state.scope.is_cancelled();
        if !state.closed && !cancelled && state.outcome.is_none() {
            state.next_ask += 1;
            let key = format!("input-{}", state.next_ask);
            state.asks.insert(
                key,
                Ask {
                    request,
                    reply,
                    deadline,
                    sent: false,
                },
            );
            drop(state);
            self.changed.notify_one();
        }
        answer
    }

    /// Return the request that the handler answers now, or `None` while it
    /// is parked.
    pub fn current(&self) -> Option<Scope> {
        let state = self.lock();
        state.parked_until.is_none().then(|| state.scope.clone())
    }

    /// Return whether no request can come back to the handler, or the
    /// request that it answers now was cancelled.
    pub fn is_cancelled(&self) -> bool {
        let state = self.lock();
        match state.parked_until {
            Some(_) => state.closed,
            None => state.scope.is_cancelled(),
        }
    }

    /// Wait until [`Self::is_cancelled`] holds.
    pub async fn cancelled(&self) {
        loop {
            let moved = self.moved.notified();
            if self.is_cancelled() {
                return;
            }
            match self.current() {
                Some(scope) => tokio::select! {
                    biased;
                    () = moved => {}
                    () = scope.cancelled() => {}
                },
                None => moved.await,
            }
        }
    }

    /// Wait for the next event of the round of the current request, and park
    /// the handler when it asks for input.
    async fn next_event(&self) -> Event {
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self.lock();
                if let Some(outcome) = state.outcome.take() {
                    state.closed = true;
                    drop(state);
                    self.moved.notify_waiters();
                    return Event::Outcome(outcome);
                }
                state.asks.retain(|_, ask| !ask.reply.is_closed());
                if state.asks.values().any(|ask| !ask.sent) {
                    let requests = state.send_asks();
                    drop(state);
                    self.moved.notify_waiters();
                    return Event::Asks(requests);
                }
            }
            changed.await;
        }
    }

    /// Resume the parked handler for `round`, to answer the request of
    /// `scope`, with the answers of that request.
    ///
    /// Each answer goes to its ask. An ask without an answer goes into the
    /// next round again, and an answer for an unknown key is ignored.
    /// Returns whether the handler was parked for `round`.
    fn resume(&self, round: u64, responses: &InputResponses, mut scope: Scope) -> bool {
        let mut state = self.lock();
        if state.closed || state.parked_until.is_none() || state.round != round {
            return false;
        }
        for (key, mut ask) in mem::take(&mut state.asks) {
            match responses.0.get(&key) {
                Some(answer) if ask.sent => drop(ask.reply.send(answer.clone())),
                _ => {
                    ask.sent = false;
                    state.asks.insert(key, ask);
                }
            }
        }
        scope.continue_progress(&state.scope);
        state.scope = scope;
        state.parked_until = None;
        drop(state);
        self.moved.notify_waiters();
        self.changed.notify_one();
        true
    }

    /// Fail the asks of the handler, and refuse further ones.
    fn close(&self) {
        {
            let mut state = self.lock();
            state.closed = true;
            state.asks.clear();
        }
        self.moved.notify_waiters();
    }

    /// Wait until the table can forget the handler: a request took its
    /// outcome, no retry came in time, or the table closed it.
    async fn released(&self) {
        loop {
            let moved = self.moved.notified();
            let until = {
                let state = self.lock();
                if state.closed {
                    return;
                }
                state.parked_until
            };
            match until {
                Some(until) => tokio::select! {
                    () = sleep_until(until) => {
                        // A retry can come at the same time.
                        if self.lock().parked_until == Some(until) {
                            return;
                        }
                    }
                    () = moved => {}
                },
                None => moved.await,
            }
        }
    }
}

impl HeldState {
    /// Mark the asks as sent in a new round, park the handler until the last
    /// of them expires, and return the requests.
    fn send_asks(&mut self) -> InputRequests {
        let now = Instant::now();
        let mut until = now;
        let mut requests = InputRequests::default();
        for (key, ask) in &mut self.asks {
            ask.sent = true;
            requests.insert(key.clone(), ask.request.clone());
            until = until.max(
                ask.deadline
                    .map_or(now + DEFAULT_LIFETIME, |deadline| deadline + RETRY_GRACE),
            );
        }
        self.round += 1;
        self.parked_until = Some(until);
        requests
    }
}

/// The round of one request with a held handler.
///
/// A round that ends without an answer from the handler, because its request
/// failed or is gone, closes the handler: no retry can name it.
pub struct Round {
    /// The table that holds the handler.
    table: Arc<HeldTable>,
    /// The handler that answers the request.
    held: Arc<Held>,
    /// The principal and the params that the request state binds to.
    binding: StateBinding,
    /// Whether the handler answered the round.
    answered: bool,
}

impl Round {
    /// Wait for the next event of the handler.
    pub async fn next_event(&self) -> Event {
        self.held.next_event().await
    }

    /// Keep the handler, which has asked for input, until the retry, and
    /// return the request state that names it.
    ///
    /// # Errors
    ///
    /// Returns an error when the table is closed, or when the principal has
    /// too many parked handlers. A handler that was parked before keeps its
    /// place.
    pub fn park(mut self) -> Result<String> {
        let (round, until) = {
            let state = self.held.lock();
            (state.round, state.parked_until)
        };
        self.table.keep(&self.held)?;
        self.answered = true;
        let lifetime = until.map_or(Duration::ZERO, |until| until - Instant::now());
        Ok(self.table.codec.seal(
            &self.binding,
            json!({ "held": [self.held.handle, round] }),
            SystemTime::now() + lifetime,
        ))
    }

    /// Record that the outcome of the handler answers the request.
    pub fn finish(mut self) {
        self.answered = true;
    }
}

impl Drop for Round {
    fn drop(&mut self) {
        if !self.answered {
            self.held
                .lock()
                .parked_until
                .get_or_insert_with(Instant::now);
            self.held.close();
        }
    }
}

/// What the request state of a request names.
pub enum OpenedState {
    /// A round of a parked handler.
    Held {
        /// The handle of the handler.
        handle: u64,
        /// The round.
        round: u64,
    },
    /// The state of an explicit input-required result, as JSON text.
    Explicit(String),
}

/// The handlers that a retry can name.
#[derive(Default)]
struct Parked {
    /// The handlers that are or were parked, keyed by handle.
    handlers: HashMap<u64, Arc<Held>>,
    /// Whether no retry can come any more.
    closed: bool,
}

/// The held handlers of a connection or an endpoint, and the codec of the
/// request state.
pub struct HeldTable {
    /// The handlers that a retry can name.
    parked: Mutex<Parked>,
    /// The tasks of the handlers.
    tasks: Mutex<JoinSet<()>>,
    /// The codec of the request state.
    codec: StateCodec,
}

impl HeldTable {
    /// Create an empty table whose request state is signed with `key`, or
    /// with a random key.
    pub fn new(key: Option<[u8; 32]>) -> Self {
        let key = key.unwrap_or_else(|| {
            let mut key = [0; 32];
            getrandom::fill(&mut key).expect("the OS provides random bytes");
            key
        });
        Self {
            parked: Mutex::default(),
            tasks: Mutex::new(JoinSet::new()),
            codec: StateCodec::new(key),
        }
    }

    /// Lock the parked handlers.
    fn parked(&self) -> MutexGuard<'_, Parked> {
        self.parked.lock().expect("held table lock")
    }

    /// Open the request state `state` of the request `binding`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InputRejected`] when the state does not verify, has
    /// expired, or belongs to another request.
    pub fn open(&self, binding: &StateBinding, state: &str) -> Result<OpenedState> {
        let mut payload = self.codec.open(binding, state, SystemTime::now())?;
        if let Some(Value::String(text)) = payload.get_mut("state").map(Value::take) {
            return Ok(OpenedState::Explicit(text));
        }
        serde_json::from_value::<(u64, u64)>(payload["held"].take())
            .map(|(handle, round)| OpenedState::Held { handle, round })
            .map_err(|_| Error::InputRejected("the request state is malformed".to_owned()))
    }

    /// Seal the state `text` of an explicit input-required result.
    pub fn seal(&self, binding: &StateBinding, text: &str) -> String {
        self.codec.seal(
            binding,
            json!({ "state": text }),
            SystemTime::now() + DEFAULT_LIFETIME,
        )
    }

    /// Start a handler for the request of `scope`. `work` makes the future
    /// that runs it.
    pub fn start<F>(
        self: &Arc<Self>,
        scope: Scope,
        binding: StateBinding,
        work: impl FnOnce(Arc<Held>) -> F,
    ) -> Round
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        let held = Arc::new(Held {
            handle: getrandom::u64().expect("the OS provides random bytes"),
            principal: binding.principal.clone(),
            state: Mutex::new(HeldState {
                asks: BTreeMap::new(),
                next_ask: 0,
                scope,
                parked_until: None,
                round: 0,
                outcome: None,
                closed: false,
            }),
            changed: Notify::new(),
            moved: Notify::new(),
        });
        let work = work(Arc::clone(&held));
        let mut tasks = self.tasks.lock().expect("held table lock");
        while tasks.try_join_next().is_some() {}
        tasks.spawn(run(Arc::clone(self), Arc::clone(&held), work));
        Round {
            table: Arc::clone(self),
            held,
            binding,
            answered: false,
        }
    }

    /// Resume the parked handler `handle` in `round`, for the request of
    /// `scope`, with the answers of that request.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InputRejected`] when the handler is gone, or was
    /// resumed in this round before.
    pub fn resume(
        self: &Arc<Self>,
        (handle, round): (u64, u64),
        responses: &InputResponses,
        scope: Scope,
        binding: StateBinding,
    ) -> Result<Round> {
        let held = self.parked().handlers.get(&handle).cloned();
        held.filter(|held| held.resume(round, responses, scope))
            .map(|held| Round {
                table: Arc::clone(self),
                held,
                binding,
                answered: false,
            })
            .ok_or_else(|| {
                Error::InputRejected("the request that asked for input is gone".to_owned())
            })
    }

    /// Keep a parked handler until it is released.
    fn keep(&self, held: &Arc<Held>) -> Result<()> {
        let mut parked = self.parked();
        if parked.closed {
            return Err(Error::ConnectionClosed);
        }
        let parked = &mut parked.handlers;
        if parked.contains_key(&held.handle) {
            return Ok(());
        }
        let of_principal = |other: &&Arc<Held>| other.principal == held.principal;
        if parked.values().filter(of_principal).count() >= MAX_PARKED {
            // A handler that is done waits only to tell a late retry.
            let done = parked
                .values()
                .filter(of_principal)
                .find(|other| other.lock().outcome.is_some())
                .map(|other| other.handle);
            match done.and_then(|handle| parked.remove(&handle)) {
                Some(done) => done.close(),
                None => {
                    return Err(Error::InternalError(
                        "too many requests wait for client input".to_owned(),
                    ));
                }
            }
        }
        parked.insert(held.handle, Arc::clone(held));
        Ok(())
    }

    /// Fail the asks of the held handlers, and park no more of them.
    ///
    /// The owner of the table calls it when no retry can come any more, and
    /// then drains the table.
    pub fn close(&self) {
        let mut parked = self.parked();
        parked.closed = true;
        for held in parked.handlers.values() {
            held.close();
        }
    }

    /// Abort the handlers that still run.
    pub fn abort(&self) {
        self.tasks.lock().expect("held table lock").abort_all();
    }

    /// Wait for every handler to finish. Dropping the future aborts those
    /// that have not.
    pub async fn drain(&self) {
        let mut tasks = mem::take(&mut *self.tasks.lock().expect("held table lock"));
        while tasks.join_next().await.is_some() {}
    }
}

/// Run a held handler until its table can forget it.
async fn run(
    table: Arc<HeldTable>,
    held: Arc<Held>,
    work: impl Future<Output = Result<Value>> + Send,
) {
    {
        let mut work = Box::pin(caught(work));
        let mut released = Box::pin(held.released());
        let outcome = tokio::select! {
            biased;
            outcome = &mut work => outcome,
            () = &mut released => {
                // The handler goes on, and sees that it can get no answer. A
                // connection that ends still delivers its outcome.
                table.parked().handlers.remove(&held.handle);
                held.close();
                work.await
            }
        };
        held.lock().outcome = Some(outcome);
    }
    held.changed.notify_one();
    held.released().await;
    table.parked().handlers.remove(&held.handle);
    held.close();
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use futures::poll;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{schema::InputRequest, server::scope::Outlet};

    /// Return the binding of a request of `principal`.
    fn binding(principal: &str) -> StateBinding {
        let principal = Some(RequestPrincipal(principal.to_owned()));
        StateBinding::new("tools/call", None, principal)
    }

    /// Start a handler of `principal` that asks once and then waits, and
    /// return its first round, which has sent the ask.
    async fn asked(table: &Arc<HeldTable>, principal: &str, cancel: CancellationToken) -> Round {
        let scope = Scope::new(Outlet::Channel(mpsc::channel(1).0)).for_request(cancel);
        let round = table.start(scope, binding(principal), |held| async move {
            let _answer = held.ask(InputRequest::ListRoots(None), None).await;
            pending().await
        });
        assert!(matches!(round.next_event().await, Event::Asks(_)));
        round
    }

    #[tokio::test]
    async fn the_limit_counts_for_each_principal() {
        let table = Arc::new(HeldTable::new(None));
        for _ in 0..MAX_PARKED {
            let round = asked(&table, "greedy", CancellationToken::new()).await;
            round.park().expect("a free place");
        }
        let round = asked(&table, "greedy", CancellationToken::new()).await;
        assert!(round.park().is_err());
        let round = asked(&table, "other", CancellationToken::new()).await;
        round.park().expect("a place of its own");
    }

    #[tokio::test]
    async fn an_answered_request_does_not_cancel_the_handler() {
        let table = Arc::new(HeldTable::new(None));
        let cancel = CancellationToken::new();
        let round = asked(&table, "user", cancel.clone()).await;
        let held = Arc::clone(&round.held);
        let cancelled = held.cancelled();
        tokio::pin!(cancelled);
        assert!(poll!(&mut cancelled).is_pending());
        round.park().expect("park");
        // The transport drops the request that the asks answered.
        cancel.cancel();
        assert!(poll!(&mut cancelled).is_pending());
        table.close();
        cancelled.await;
    }
}
