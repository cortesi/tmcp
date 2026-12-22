//! Tool calls and single requests, at the call site.

use std::{
    future::IntoFuture,
    result::Result as StdResult,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use serde::{Serialize, Serializer, ser::Error as _};
use serde_json::{Value, json};
use tmcp::{
    Arguments, Client, ClientCtx, ClientHandler, Error, PendingRequest, Result,
    schema::{
        CallToolResponse, ClientCapabilities, ClientRequest, ElicitRequestParams, ElicitResult,
        Era, ListToolsResult,
    },
};
use tokio::{
    join,
    sync::Notify,
    time::{Instant, sleep, timeout},
};

use crate::peer::{PROMPT, Peer, connect, connected, ping};

/// How a client handler answers elicitation.
enum Answer {
    /// Accept after a delay.
    AcceptAfter(Duration),
    /// Fail.
    Refuse,
}

/// A client handler that counts the elicitations that it sees.
struct Asked {
    /// The answer to each elicitation.
    answer: Answer,
    /// The number of elicitations.
    count: Arc<AtomicUsize>,
}

#[async_trait]
impl ClientHandler for Asked {
    async fn elicit(&self, _ctx: &ClientCtx, _params: ElicitRequestParams) -> Result<ElicitResult> {
        self.count.fetch_add(1, Ordering::Relaxed);
        match self.answer {
            Answer::AcceptAfter(delay) => {
                sleep(delay).await;
                Ok(serde_json::from_value(json!({"action": "accept"}))?)
            }
            Answer::Refuse => Err(Error::InvalidRequest("nobody is there".to_owned())),
        }
    }
}

/// Return a client that answers elicitation and accepts tasks, and the count
/// of its elicitations.
fn asked(answer: Answer) -> (Client<Asked>, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let client = Client::new("client", "1")
        .with_capabilities(
            ClientCapabilities::default()
                .with_elicitation()
                .with_tasks(),
        )
        .with_handler(Asked {
            answer,
            count: Arc::clone(&count),
        });
    (client, count)
}

/// The input requests of one round.
fn questions() -> Value {
    json!({"name": {"method": "elicitation/create", "params": {
        "mode": "form", "message": "name?",
        "requestedSchema": {"type": "object", "properties": {}}
    }}})
}

/// A result that asks for client input.
fn input_required() -> Value {
    json!({"resultType": "input_required", "inputRequests": questions(), "requestState": "state"})
}

/// A result with the text "done".
fn done() -> Value {
    json!({"resultType": "complete", "content": [{"type": "text", "text": "done"}]})
}

/// The task "job" with `status` and the fields of `extra`.
fn task(result_type: &str, status: &str, extra: &Value) -> Value {
    let mut task = json!({
        "resultType": result_type, "taskId": "job", "status": status,
        "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z",
        "ttlMs": null, "pollIntervalMs": 10
    });
    for (key, value) in extra.as_object().expect("an object") {
        task[key] = value.clone();
    }
    task
}

/// Assert that the next message of the client cancels the request `id`.
async fn assert_cancelled(peer: &mut Peer, id: &Value) {
    let notice = peer.recv().await;
    assert_eq!(notice["method"], "notifications/cancelled", "{notice}");
    assert_eq!(notice["params"]["requestId"], *id);
}

#[tokio::test]
async fn calls_run_at_the_same_time_and_in_spawned_tasks() {
    let (client, mut peer) = connected(Era::Modern).await;
    let client = Arc::new(client);
    let spawned = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.call_tool("spawned", ()).await }
    });
    let (first, second, ()) = join!(
        client.call_tool("first", ()).into_future(),
        client.call_tool("second", ()).into_future(),
        async {
            // Answer none before all three are there.
            let mut calls = Vec::new();
            for _ in 0..3 {
                calls.push(peer.recv().await);
            }
            for call in calls {
                peer.answer(&call["id"], done()).await;
            }
        }
    );
    assert_eq!(first.expect("first").text(), Some("done"));
    assert_eq!(second.expect("second").text(), Some("done"));
    let spawned = spawned.await.expect("join").expect("spawned");
    assert_eq!(spawned.text(), Some("done"));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_call_cancels_its_request() {
    let (client, mut peer) = connected(Era::Modern).await;
    timeout(Duration::from_secs(1), client.call_tool("slow", ()))
        .await
        .expect_err("no response");
    let call = peer.recv().await;
    assert_eq!(call["params"]["name"], "slow");
    assert_cancelled(&mut peer, &call["id"]).await;

    // A call that is never awaited sends nothing.
    drop(client.call_tool("never", ()));
    ping(&client, &mut peer).await;
}

#[tokio::test]
async fn a_call_carries_its_metadata() {
    let (client, mut peer) = connected(Era::Modern).await;
    let call = client
        .call_tool("tool", json!({"a": 1}))
        .with_progress_token("progress")
        .with_meta("example.com/trace", "t1");
    let (result, request) = join!(call.into_future(), peer.serve("tools/call", done()));
    result.expect("call");
    let params = &request["params"];
    assert_eq!(params["arguments"], json!({"a": 1}));
    assert_eq!(params["_meta"]["progressToken"], "progress");
    assert_eq!(params["_meta"]["example.com/trace"], "t1");
}

/// A value that does not serialize.
struct Broken;

impl Serialize for Broken {
    fn serialize<S: Serializer>(&self, _serializer: S) -> StdResult<S::Ok, S::Error> {
        Err(S::Error::custom("broken arguments"))
    }
}

#[tokio::test]
async fn arguments_that_do_not_serialize_fail_the_call() {
    let (client, mut peer) = connected(Era::Modern).await;
    let error = client.call_tool("tool", Broken).await.expect_err("broken");
    assert!(error.to_string().contains("broken arguments"), "{error}");
    ping(&client, &mut peer).await;
}

#[tokio::test(start_paused = true)]
async fn the_deadline_of_a_call_covers_its_rounds() {
    let (client, _) = asked(Answer::AcceptAfter(Duration::from_secs(4)));
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;

    // The time for the answer counts.
    let (result, retry) = join!(
        client
            .call_tool("ask", ())
            .with_timeout(Duration::from_secs(6))
            .into_future(),
        async {
            peer.serve("tools/call", input_required()).await;
            peer.serve("tools/call", done()).await
        }
    );
    assert_eq!(result.expect("call").text(), Some("done"));
    assert_eq!(retry["params"]["requestState"], "state");
    assert_eq!(
        retry["params"]["inputResponses"]["name"]["action"],
        "accept"
    );

    // Two rounds, each shorter than the deadline, do not extend it.
    let (result, last) = join!(
        client
            .call_tool("ask", ())
            .with_timeout(Duration::from_secs(6))
            .into_future(),
        async {
            peer.serve("tools/call", input_required()).await;
            peer.serve("tools/call", input_required()).await
        }
    );
    let error = result.expect_err("the call is too long");
    assert!(
        matches!(&error, Error::Timeout { request_id: Some(id), timeout_ms: 6_000 } if id == "tools/call ask"),
        "{error:?}"
    );
    assert_eq!(last["method"], "tools/call");
}

#[tokio::test]
async fn a_client_refuses_an_input_request_that_it_did_not_declare() {
    let (client, count) = asked(Answer::AcceptAfter(Duration::ZERO));
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;
    for (method, params) in [
        (
            "elicitation/create",
            json!({"mode": "url", "message": "m", "url": "https://example.com"}),
        ),
        (
            "sampling/createMessage",
            json!({"messages": [], "maxTokens": 5}),
        ),
    ] {
        let input = json!({
            "resultType": "input_required",
            "inputRequests": {"ask": {"method": method, "params": params}}
        });
        let (result, _) = join!(
            client.call_tool("ask", ()).into_future(),
            peer.serve("tools/call", input)
        );
        let error = result.expect_err("the client did not declare it");
        assert!(
            matches!(error, Error::MissingClientCapability(_)),
            "{method}: {error:?}"
        );
    }
    assert_eq!(count.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn many_rounds_run_up_to_the_limit_and_no_answer_is_lost() {
    let (client, count) = asked(Answer::AcceptAfter(Duration::ZERO));
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;
    let (result, ()) = join!(client.call_tool("ask", ()).into_future(), async {
        for _ in 0..12 {
            peer.serve("tools/call", input_required()).await;
        }
        peer.serve("tools/call", done()).await;
    });
    result.expect("twelve rounds");
    assert_eq!(count.swap(0, Ordering::Relaxed), 12);

    let client = client.with_input_rounds(2);
    let (result, ()) = join!(client.call_tool("ask", ()).into_future(), async {
        for _ in 0..3 {
            peer.serve("tools/call", input_required()).await;
        }
    });
    let error = result.expect_err("a third round");
    assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    // Nobody answers the round that the client refuses.
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_task_that_the_client_cannot_answer_is_cancelled() {
    let (client, _) = asked(Answer::Refuse);
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;
    let asks = task(
        "complete",
        "input_required",
        &json!({"inputRequests": questions()}),
    );
    let (result, ()) = join!(client.call_tool("job", ()).into_future(), async {
        peer.serve("tools/call", task("task", "working", &json!({})))
            .await;
        peer.serve("tasks/get", asks).await;
    });
    let error = result.expect_err("no answer");
    assert!(error.to_string().contains("nobody is there"), "{error}");
    let cancel = peer
        .serve("tasks/cancel", json!({"resultType": "complete"}))
        .await;
    assert_eq!(cancel["params"]["taskId"], "job");
}

#[tokio::test]
async fn a_dropped_call_cancels_the_task_that_it_waits_for() {
    let (client, _) = asked(Answer::Refuse);
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;
    let client = Arc::new(client);
    let stop = Arc::new(Notify::new());
    let call = tokio::spawn({
        let (client, stop) = (Arc::clone(&client), Arc::clone(&stop));
        async move {
            tokio::select! {
                _ = client.call_tool("job", ()).into_future() => panic!("the task never ends"),
                () = stop.notified() => {}
            }
        }
    });
    let working = |kind| task(kind, "working", &json!({}));
    peer.serve("tools/call", working("task")).await;
    peer.serve("tasks/get", working("complete")).await;
    stop.notify_one();
    call.await.expect("join");
    // Another poll can come first.
    timeout(PROMPT, async {
        loop {
            let request = peer.recv().await;
            if request["method"] == "tasks/cancel" {
                assert_eq!(request["params"]["taskId"], "job");
                break;
            }
        }
    })
    .await
    .expect("the task is cancelled");
}

#[tokio::test]
async fn a_finished_task_is_not_cancelled() {
    let (client, _) = asked(Answer::Refuse);
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;
    let finished = task("complete", "completed", &json!({"result": done()}));
    let (result, ()) = join!(client.call_tool("job", ()).into_future(), async {
        peer.serve("tools/call", task("task", "working", &json!({})))
            .await;
        peer.serve("tasks/get", finished).await;
    });
    assert_eq!(result.expect("call").text(), Some("done"));

    // A caller that takes the task keeps it.
    let (response, _) = join!(
        client.call_tool("job", ()).response(),
        peer.serve("tools/call", task("task", "working", &json!({})))
    );
    assert!(matches!(response, Ok(CallToolResponse::Task(_))));
    ping(&client, &mut peer).await;
}

/// A caller that keeps a request for later: its future has a name.
struct Listing {
    /// The request.
    tools: PendingRequest<ListToolsResult>,
}

#[tokio::test]
async fn a_pending_request_waits_in_a_struct_and_cancels_on_drop() {
    let (client, mut peer) = connected(Era::Modern).await;
    let list = async || Listing {
        tools: client
            .request(ClientRequest::list_tools(None), PROMPT)
            .await
            .expect("send"),
    };
    let first = list().await;
    let second = list().await;
    let ids = [first.tools.id().clone(), second.tools.id().clone()];
    drop(second);

    let sent = peer.recv().await;
    assert_eq!(sent["id"], serde_json::to_value(&ids[0]).expect("an ID"));
    peer.recv().await;
    assert_cancelled(&mut peer, &serde_json::to_value(&ids[1]).expect("an ID")).await;
    let page = json!({"resultType": "complete", "tools": [], "ttlMs": 0, "cacheScope": "private"});
    peer.answer(&sent["id"], page).await;
    let listed = first.tools.await.expect("the response");
    assert!(listed.tools.is_empty());
}

#[tokio::test]
async fn a_request_has_the_deadline_of_its_caller_from_the_start_of_its_send() {
    // The server reads nothing, and its buffer is smaller than the request.
    let (client, _peer) = connect(Client::new("client", "1"), Era::Modern, 1024).await;
    let request = ClientRequest::call_tool(
        "large",
        Some(Arguments::from_struct(json!({"data": "x".repeat(4096)})).expect("arguments")),
    );
    let sent = client.request::<Value>(request, Duration::from_millis(50));
    let error = timeout(PROMPT, sent)
        .await
        .expect("the deadline ends the send")
        .expect_err("a blocked send");
    assert!(
        matches!(
            &error,
            Error::Timeout {
                request_id: Some(_),
                timeout_ms: 50
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_task_that_asks_too_often_is_cancelled() {
    let (client, count) = asked(Answer::AcceptAfter(Duration::ZERO));
    let client = client.with_input_rounds(2);
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;
    let (result, ()) = join!(client.call_tool("job", ()).into_future(), async {
        peer.serve("tools/call", task("task", "working", &json!({})))
            .await;
        for round in 0..3 {
            let question = questions()["name"].clone();
            let asks = json!({"inputRequests": {format!("name-{round}"): question}});
            peer.serve("tasks/get", task("complete", "input_required", &asks))
                .await;
            if round < 2 {
                peer.serve("tasks/update", json!({"resultType": "complete"}))
                    .await;
            }
        }
    });
    let error = result.expect_err("a third round");
    assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    assert_eq!(count.load(Ordering::Relaxed), 2);
    peer.serve("tasks/cancel", json!({"resultType": "complete"}))
        .await;
}

#[tokio::test(start_paused = true)]
async fn the_first_poll_of_a_task_waits_for_its_interval() {
    let (client, _) = asked(Answer::Refuse);
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;
    let slow = json!({"pollIntervalMs": 5000});
    let (result, waited) = join!(client.call_tool("job", ()).into_future(), async {
        peer.serve("tools/call", task("task", "working", &slow))
            .await;
        let created = Instant::now();
        let finished = task("complete", "completed", &json!({"result": done()}));
        // The poll comes later than any prompt message.
        let poll = peer.lines.next_line().await.expect("read").expect("a poll");
        let poll: Value = serde_json::from_str(&poll).expect("a message");
        assert_eq!(poll["method"], "tasks/get");
        peer.answer(&poll["id"], finished).await;
        created.elapsed()
    });
    result.expect("the result of the task");
    assert!(waited >= Duration::from_secs(5), "{waited:?}");
}

#[tokio::test]
async fn a_disconnect_sends_the_cancellation_of_an_abandoned_call() {
    for era in [Era::Modern, Era::Legacy] {
        let (mut client, mut peer) = connected(era).await;
        let call = client
            .call_tool("slow", Arguments::new())
            .with_timeout(Duration::from_millis(20));
        call.await.expect_err("no answer");
        client.disconnect().await;
        let call = peer.recv().await;
        assert_cancelled(&mut peer, &call["id"]).await;
    }
}
