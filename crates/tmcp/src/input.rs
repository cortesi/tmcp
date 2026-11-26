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
//! The request state names the held handler in a sealed token, so a retry
//! only resumes a handler of the same method, params, and expiry. A retry is
//! the only way to a held handler; a handler whose retry never comes keeps
//! running until its asks time out, and its result is dropped.

use std::{
    collections::{BTreeMap, HashMap},
    mem,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    Error, RequestStateCodec, Result, StateBinding,
    schema::{InputRequest, InputRequests, InputResponses, LoggingLevel, ProgressToken},
};

/// The prefix of the request state of a held handler. State without it
/// belongs to a handler that keeps its own state.
const HELD_STATE_PREFIX: &str = "tmcp1.";

/// How long a held handler waits for its retry.
const HELD_TTL: Duration = Duration::from_secs(600);

/// The most handlers that one connection holds at once.
const MAX_HELD: usize = 256;

/// The request that a held handler answers now.
#[derive(Clone)]
pub struct Current {
    /// The cancellation of the request.
    pub cancel: CancellationToken,
    /// The progress token of the request.
    pub progress_token: Option<ProgressToken>,
    /// The progress counter of the request.
    pub progress_counter: Arc<AtomicU64>,
    /// The log level of the request.
    pub log_level: Option<LoggingLevel>,
}

/// One request for input that waits for its answer.
struct Ask {
    /// The request for input.
    request: InputRequest,
    /// Where the answer goes.
    reply: oneshot::Sender<Value>,
}

/// The mutable state of a held handler.
struct HeldState {
    /// Asks that no input-required result has carried yet.
    pending: Vec<(String, Ask)>,
    /// Asks that an input-required result carried, keyed as sent.
    sent: BTreeMap<String, Ask>,
    /// The outcome of the handler, once it finishes.
    outcome: Option<Result<Value>>,
    /// The request that the handler answers now, or `None` while it waits
    /// for a retry.
    current: Option<Current>,
    /// The key of the next ask.
    next_key: u64,
}

/// A handler that may ask for client input across the requests of one
/// multi round-trip exchange.
pub struct Held {
    /// The ID of the handler in the table of its connection.
    handle: u64,
    /// The state of the handler.
    state: Mutex<HeldState>,
    /// Wakes the dispatcher when an ask or the outcome arrives.
    changed: Notify,
    /// Wakes waiters on the cancellation of the current request when the
    /// handler moves to another request.
    rebound: Notify,
    /// When the handler expires without a retry.
    expires: Mutex<Instant>,
}

/// What the dispatcher of a round answers.
pub enum Event {
    /// The handler finished with this outcome.
    Outcome(Result<Value>),
    /// The handler asks for input: answer with an input-required result.
    Asks(InputRequests),
}

impl Held {
    /// Create a held handler that answers `current`.
    fn new(handle: u64, current: Current) -> Self {
        Self {
            handle,
            state: Mutex::new(HeldState {
                pending: Vec::new(),
                sent: BTreeMap::new(),
                outcome: None,
                current: Some(current),
                next_key: 1,
            }),
            changed: Notify::new(),
            rebound: Notify::new(),
            expires: Mutex::new(Instant::now() + HELD_TTL),
        }
    }

    /// Lock the state of the handler.
    fn lock(&self) -> MutexGuard<'_, HeldState> {
        self.state.lock().expect("held handler lock")
    }

    /// Ask for client input, and return the receiver of the answer.
    pub fn ask(&self, request: InputRequest) -> oneshot::Receiver<Value> {
        let (reply, answer) = oneshot::channel();
        {
            let mut state = self.lock();
            let key = format!("input-{}", state.next_key);
            state.next_key += 1;
            state.pending.push((key, Ask { request, reply }));
        }
        self.changed.notify_one();
        answer
    }

    /// Record the outcome of the handler.
    pub fn finish(&self, outcome: Result<Value>) {
        self.lock().outcome = Some(outcome);
        self.changed.notify_one();
    }

    /// Wait for the next event of the round: the outcome, or asks to send.
    pub async fn next_event(&self) -> Event {
        loop {
            let notified = self.changed.notified();
            {
                let mut state = self.lock();
                if let Some(outcome) = state.outcome.take() {
                    return Event::Outcome(outcome);
                }
                if !state.pending.is_empty() {
                    let mut requests = InputRequests::default();
                    for (key, ask) in mem::take(&mut state.pending) {
                        requests.insert(key.clone(), ask.request.clone());
                        state.sent.insert(key, ask);
                    }
                    state.current = None;
                    drop(state);
                    self.rebound.notify_waiters();
                    return Event::Asks(requests);
                }
            }
            notified.await;
        }
    }

    /// Resume the handler for the retry `current`, with its answers.
    ///
    /// Each answer goes to its ask. A sent ask without an answer goes into
    /// the next round again, and an answer for an unknown key is ignored.
    fn resume(&self, responses: Option<&InputResponses>, current: Current) {
        let mut state = self.lock();
        let sent = mem::take(&mut state.sent);
        for (key, ask) in sent {
            match responses.and_then(|responses| responses.0.get(&key)) {
                Some(answer) => drop(ask.reply.send(answer.clone())),
                None => state.pending.push((key, ask)),
            }
        }
        state.current = Some(current);
        drop(state);
        *self.expires.lock().expect("held expiry lock") = Instant::now() + HELD_TTL;
        self.rebound.notify_waiters();
        self.changed.notify_one();
    }

    /// Return the request that the handler answers now.
    pub fn current(&self) -> Option<Current> {
        self.lock().current.clone()
    }

    /// Wait until the request that the handler answers is cancelled.
    pub async fn cancelled(&self) {
        loop {
            let rebound = self.rebound.notified();
            match self.current() {
                Some(current) => {
                    tokio::select! {
                        () = current.cancel.cancelled() => return,
                        () = rebound => {}
                    }
                }
                None => rebound.await,
            }
        }
    }

    /// Return whether the held handler has expired.
    fn expired(&self, now: Instant) -> bool {
        now >= *self.expires.lock().expect("held expiry lock")
    }
}

/// The held handlers of one connection, and the codec of their request
/// state.
pub struct HeldTable {
    /// The held handlers, keyed by handle.
    held: Mutex<HashMap<u64, Arc<Held>>>,
    /// The next handle.
    next_handle: AtomicU64,
    /// The codec of the request state.
    codec: RequestStateCodec,
}

impl Default for HeldTable {
    fn default() -> Self {
        Self::new()
    }
}

impl HeldTable {
    /// Create an empty table with a random secret key.
    pub fn new() -> Self {
        let mut key = [0; 32];
        getrandom::fill(&mut key).expect("the OS provides random bytes");
        Self {
            held: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            codec: RequestStateCodec::new(key, HELD_TTL),
        }
    }

    /// Start a held handler for `current`.
    pub fn start(&self, current: Current) -> Arc<Held> {
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        Arc::new(Held::new(handle, current))
    }

    /// Keep `held` until its retry, and return the request state that names
    /// it for the request `binding`.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the connection holds too many
    /// handlers.
    pub fn park(&self, held: &Arc<Held>, binding: &StateBinding) -> Result<String> {
        let mut table = self.held.lock().expect("held table lock");
        let now = Instant::now();
        table.retain(|_, held| !held.expired(now));
        if table.len() >= MAX_HELD {
            return Err(Error::InternalError(
                "too many requests wait for client input".to_owned(),
            ));
        }
        table.insert(held.handle, Arc::clone(held));
        let token = self
            .codec
            .seal(binding, json!({ "held": held.handle }), SystemTime::now());
        Ok(format!("{HELD_STATE_PREFIX}{token}"))
    }

    /// Forget a held handler that has finished.
    pub fn forget(&self, held: &Held) {
        self.held
            .lock()
            .expect("held table lock")
            .remove(&held.handle);
    }

    /// Resume the held handler that `state` names, for the retry `current`
    /// of the request `binding`, with the answers of the retry.
    ///
    /// Returns `None` for state that does not belong to a held handler.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InputExpired`] when the state names a held handler
    /// but does not verify, has expired, belongs to another request, or names
    /// a handler that is gone.
    pub fn resume(
        &self,
        state: &str,
        binding: &StateBinding,
        responses: Option<&InputResponses>,
        current: Current,
    ) -> Option<Result<Arc<Held>>> {
        let token = state.strip_prefix(HELD_STATE_PREFIX)?;
        Some(self.resume_token(token, binding, responses, current))
    }

    /// Resume the held handler of a verified token.
    fn resume_token(
        &self,
        token: &str,
        binding: &StateBinding,
        responses: Option<&InputResponses>,
        current: Current,
    ) -> Result<Arc<Held>> {
        let payload = self.codec.open(binding, token, SystemTime::now())?;
        let handle = payload
            .get("held")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::InputExpired("the request state is malformed".to_owned()))?;
        let held = self
            .held
            .lock()
            .expect("held table lock")
            .get(&handle)
            .cloned()
            .ok_or_else(|| {
                Error::InputExpired("the request that asked for input is gone".to_owned())
            })?;
        held.resume(responses, current);
        Ok(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ElicitRequestFormParams, ElicitRequestParams, ElicitSchema};

    fn current(log_level: Option<LoggingLevel>) -> Current {
        Current {
            cancel: CancellationToken::new(),
            progress_token: None,
            progress_counter: Arc::new(AtomicU64::new(0)),
            log_level,
        }
    }

    fn elicit() -> InputRequest {
        InputRequest::Elicit(Box::new(ElicitRequestParams::Form(
            ElicitRequestFormParams {
                mode: None,
                message: "name?".to_owned(),
                requested_schema: ElicitSchema {
                    schema: None,
                    schema_type: "object".to_owned(),
                    properties: Default::default(),
                    required: None,
                },
                task: None,
                _meta: None,
            },
        )))
    }

    fn binding() -> StateBinding {
        StateBinding::new("tools/call", None, None)
    }

    #[tokio::test]
    async fn an_ask_parks_and_a_retry_answers_it() {
        let table = HeldTable::new();
        let held = table.start(current(None));
        let answer = held.ask(elicit());
        let Event::Asks(requests) = held.next_event().await else {
            panic!("expected asks")
        };
        assert!(held.current().is_none());
        let state = table.park(&held, &binding()).unwrap();

        let mut responses = InputResponses::default();
        let key = requests.0.keys().next().unwrap().clone();
        responses.0.insert(key, json!({"action": "accept"}));
        let resumed = table
            .resume(
                &state,
                &binding(),
                Some(&responses),
                current(Some(LoggingLevel::Info)),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            resumed.current().unwrap().log_level,
            Some(LoggingLevel::Info)
        );
        assert_eq!(answer.await.unwrap(), json!({"action": "accept"}));

        held.finish(Ok(json!({"done": true})));
        let Event::Outcome(outcome) = held.next_event().await else {
            panic!("expected the outcome")
        };
        assert_eq!(outcome.unwrap(), json!({"done": true}));
    }

    #[tokio::test]
    async fn a_retry_without_the_answer_asks_again() {
        let table = HeldTable::new();
        let held = table.start(current(None));
        let _answer = held.ask(elicit());
        let Event::Asks(_) = held.next_event().await else {
            panic!("expected asks")
        };
        let state = table.park(&held, &binding()).unwrap();
        let held = table
            .resume(&state, &binding(), None, current(Some(LoggingLevel::Info)))
            .unwrap()
            .unwrap();
        assert!(matches!(held.next_event().await, Event::Asks(_)));
    }

    #[test]
    fn foreign_and_misbound_state_is_told_apart() {
        let table = HeldTable::new();
        assert!(
            table
                .resume("user-state", &binding(), None, current(None))
                .is_none()
        );
        let held = table.start(current(None));
        let state = table.park(&held, &binding()).unwrap();
        let other = StateBinding::new("prompts/get", None, None);
        assert!(matches!(
            table.resume(&state, &other, None, current(Some(LoggingLevel::Info))),
            Some(Err(Error::InputExpired(_)))
        ));
        assert!(matches!(
            table.resume(
                "tmcp1.forged.tag",
                &binding(),
                None,
                current(Some(LoggingLevel::Info))
            ),
            Some(Err(Error::InputExpired(_)))
        ));
    }
}
