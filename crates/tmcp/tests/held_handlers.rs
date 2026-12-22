//! The life of a handler that waits for client input on a modern connection:
//! its rounds, its expiry, and its end.

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx, ServerHandler,
        handle_request,
        schema::{
            CallToolResponse, CallToolResult, ClientCapabilities, ClientRequest,
            ElicitRequestParams, ElicitResult, ElicitSchema, InputRequiredResult, ProtocolVersion,
            RequestId, ServerDescription,
        },
        testutils::WireConnection,
    };
    use tokio::{
        sync::mpsc,
        task::yield_now,
        time::{sleep, timeout},
    };
    use tokio_util::sync::CancellationToken;

    /// The longest that a step of a test may take.
    const STEP: Duration = Duration::from_secs(5);

    /// A form without fields.
    fn form() -> ElicitRequestParams {
        ElicitRequestParams::form("Go on?", ElicitSchema::new())
    }

    /// Return the text for the outcome of an ask.
    fn outcome(answer: Result<ElicitResult>) -> String {
        match answer {
            Ok(answer) => format!("{:?}", answer.action),
            Err(Error::Timeout { .. }) => "timeout".to_owned(),
            Err(Error::Cancelled { .. }) => "cancelled".to_owned(),
            Err(Error::ConnectionClosed) => "closed".to_owned(),
            Err(error) => format!("{error:?}"),
        }
    }

    /// A server whose tools wait for client input in different ways.
    #[derive(Clone)]
    struct Waiting {
        /// Where a tool reports what it sees.
        events: mpsc::UnboundedSender<String>,
        /// The context that the `leave` tool keeps.
        kept: Arc<Mutex<Option<ServerCtx>>>,
    }

    impl Waiting {
        /// Return a server and its events.
        fn new() -> (Self, mpsc::UnboundedReceiver<String>) {
            let (events, received) = mpsc::unbounded_channel();
            let kept = Arc::default();
            (Self { events, kept }, received)
        }

        /// Connect a wire client.
        async fn connect(&self) -> WireConnection {
            let server = self.clone();
            WireConnection::start_server(Server::new(move || server.clone()))
                .await
                .expect("start server")
        }

        /// Report `event`.
        fn report(&self, event: &str) {
            drop(self.events.send(event.to_owned()));
        }
    }

    #[async_trait]
    impl ServerHandler for Waiting {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("waiting").with_tools())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            let text = match name.as_str() {
                "ask" => outcome(ctx.elicit(form()).await),
                "ask_then_work" => {
                    let answer = ctx.elicit(form()).await?;
                    self.report("working");
                    sleep(Duration::from_secs(1)).await;
                    outcome(Ok(answer))
                }
                "work_then_ask" => {
                    sleep(Duration::from_secs(11 * 60)).await;
                    outcome(ctx.elicit(form()).await)
                }
                "ask_forever" => outcome(ctx.elicit_with_timeout(form(), Duration::ZERO).await),
                "ask_large" => {
                    let message = "x".repeat(65 * 1024 * 1024);
                    let form = ElicitRequestParams::form(message, ElicitSchema::new());
                    outcome(ctx.elicit(form).await)
                }
                "ask_long" => outcome(
                    ctx.elicit_with_timeout(form(), Duration::from_secs(50 * 60))
                        .await,
                ),
                "ask_and_give_up" => {
                    let first = ctx
                        .elicit_with_timeout(form(), Duration::from_secs(1))
                        .await;
                    self.report(&outcome(first));
                    sleep(Duration::from_secs(5)).await;
                    "gave up".to_owned()
                }
                "leave" => {
                    *self.kept.lock().unwrap() = Some(ctx.clone());
                    "left".to_owned()
                }
                "explicit" => match ctx.input::<ElicitResult>("go")? {
                    Some(answer) => outcome(Ok(answer)),
                    None => {
                        return Err(InputRequiredResult::new()
                            .elicit("go", form())
                            .with_state(&"step")?
                            .into());
                    }
                },
                "state_only" => match ctx.input_state::<String>()? {
                    Some(state) => state,
                    None => return Err(InputRequiredResult::new().with_state(&"later")?.into()),
                },
                "empty" => return Err(InputRequiredResult::new().into()),
                other => return Err(Error::ToolNotFound(other.to_owned())),
            };
            self.report(&text);
            Ok(CallToolResult::new().with_text_content(text).into())
        }
    }

    /// Return a modern call of the tool `name` that retries `earlier`, with an
    /// acceptance of each input request when `answered`.
    fn retry(id: i64, name: &str, earlier: &Value, answered: bool) -> Value {
        let mut request = call(id, name, &json!({"elicitation": {}}));
        request["params"]["requestState"] = earlier["result"]["requestState"].clone();
        if answered {
            let responses = earlier["result"]["inputRequests"]
                .as_object()
                .expect("input requests")
                .keys()
                .map(|key| (key.clone(), json!({"action": "accept", "content": {}})))
                .collect();
            request["params"]["inputResponses"] = Value::Object(responses);
        }
        request
    }

    /// Return a modern call of the tool `name`.
    fn call(id: i64, name: &str, capabilities: &Value) -> Value {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": capabilities
            }}
        })
    }

    /// Call the tool `name`, and return the input-required response.
    async fn ask(conn: &mut WireConnection, id: i64, name: &str) -> Value {
        conn.send(&call(id, name, &json!({"elicitation": {}})))
            .await;
        let response = conn.recv().await;
        assert_eq!(
            response["result"]["resultType"], "input_required",
            "{response}"
        );
        response
    }

    #[tokio::test(start_paused = true)]
    async fn a_round_takes_one_retry() {
        let (server, mut events) = Waiting::new();
        let mut conn = server.connect().await;
        let asked = ask(&mut conn, 1, "ask_then_work").await;
        conn.send(&retry(2, "ask_then_work", &asked, true)).await;
        assert_eq!(events.recv().await.unwrap(), "working");
        conn.send(&retry(3, "ask_then_work", &asked, true)).await;
        let refused = conn.recv().await;
        assert_eq!(refused["id"], 3);
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        let done = conn.recv().await;
        assert_eq!(done["id"], 2);
        assert_eq!(done["result"]["content"][0]["text"], "Accept");
        // Nor can a used state start the round again once the call is over.
        conn.send(&retry(4, "ask_then_work", &asked, true)).await;
        assert_eq!(conn.recv().await["error"]["code"], -32602);
    }

    #[tokio::test(start_paused = true)]
    async fn the_expiry_follows_the_deadline_of_the_ask() {
        // Work before the ask does not count.
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        conn.send(&call(1, "work_then_ask", &json!({"elicitation": {}})))
            .await;
        sleep(Duration::from_secs(11 * 60)).await;
        let late = conn.recv().await;
        let _other = ask(&mut conn, 2, "ask").await;
        conn.send(&retry(3, "work_then_ask", &late, true)).await;
        let done = conn.recv().await;
        assert_eq!(done["result"]["content"][0]["text"], "Accept", "{done}");

        // A long deadline keeps the handler as long as it says.
        let asked = ask(&mut conn, 4, "ask_long").await;
        sleep(Duration::from_secs(45 * 60)).await;
        let _other = ask(&mut conn, 5, "ask").await;
        conn.send(&retry(6, "ask_long", &asked, true)).await;
        let done = conn.recv().await;
        assert_eq!(done["result"]["content"][0]["text"], "Accept", "{done}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_without_a_deadline_ends_when_no_retry_comes() {
        let (server, mut events) = Waiting::new();
        let mut conn = server.connect().await;
        let _asked = ask(&mut conn, 1, "ask_forever").await;
        let seen = timeout(Duration::from_secs(24 * 3600), events.recv())
            .await
            .expect("the handler expires");
        assert_eq!(seen.unwrap(), "cancelled");
    }

    #[tokio::test]
    async fn waiting_asks_fail_when_the_connection_ends() {
        for stop in [false, true] {
            let (server, mut events) = Waiting::new();
            let mut conn = server.connect().await;
            let _asked = ask(&mut conn, 1, "ask_forever").await;
            if stop {
                timeout(STEP, conn.server.stop())
                    .await
                    .expect("stop")
                    .expect("join");
            } else {
                drop(conn);
            }
            let seen = timeout(STEP, events.recv()).await.expect("the ask fails");
            assert_eq!(seen.unwrap(), "closed", "stop: {stop}");
        }
    }

    #[tokio::test]
    async fn an_ask_after_the_handler_is_done_fails_at_once() {
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        conn.send(&call(1, "leave", &json!({"elicitation": {}})))
            .await;
        assert_eq!(conn.recv().await["id"], 1);
        let kept = server.kept.lock().unwrap().take().unwrap();
        let answer = timeout(STEP, kept.elicit(form())).await.expect("at once");
        assert_eq!(outcome(answer), "cancelled");
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_that_the_handler_dropped_is_not_sent_again() {
        let (server, mut events) = Waiting::new();
        let mut conn = server.connect().await;
        let asked = ask(&mut conn, 1, "ask_and_give_up").await;
        assert_eq!(events.recv().await.unwrap(), "timeout");
        conn.send(&retry(2, "ask_and_give_up", &asked, false)).await;
        sleep(Duration::from_secs(10)).await;
        let done = conn.recv().await;
        assert_eq!(done["result"]["content"][0]["text"], "gave up", "{done}");
    }

    #[tokio::test]
    async fn each_round_checks_the_capabilities_of_its_request() {
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        // An explicit request for input.
        conn.send(&call(1, "explicit", &json!({}))).await;
        assert_eq!(conn.recv().await["error"]["code"], -32021);
        // A retry that no longer declares what the open ask needs.
        let asked = ask(&mut conn, 2, "ask").await;
        let mut fewer = retry(3, "ask", &asked, false);
        fewer["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] = json!({});
        conn.send(&fewer).await;
        assert_eq!(conn.recv().await["error"]["code"], -32021);
    }

    #[tokio::test]
    async fn an_explicit_result_needs_content_and_its_own_state() {
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        conn.send(&call(1, "empty", &json!({"elicitation": {}})))
            .await;
        assert_eq!(conn.recv().await["error"]["code"], -32603);

        let asked = ask(&mut conn, 2, "explicit").await;
        let mut tampered = retry(3, "explicit", &asked, true);
        let state = tampered["params"]["requestState"].as_str().unwrap();
        tampered["params"]["requestState"] = Value::from(format!("x{state}"));
        conn.send(&tampered).await;
        assert_eq!(conn.recv().await["error"]["code"], -32602);
        // The state belongs to its params.
        let mut other = retry(4, "explicit", &asked, true);
        other["params"]["arguments"] = json!({"a": 1});
        conn.send(&other).await;
        assert_eq!(conn.recv().await["error"]["code"], -32602);

        conn.send(&retry(5, "explicit", &asked, true)).await;
        assert_eq!(conn.recv().await["result"]["content"][0]["text"], "Accept");
        // A handler can do without its state.
        let mut stateless = retry(6, "explicit", &asked, true);
        stateless["params"]
            .as_object_mut()
            .unwrap()
            .remove("requestState");
        conn.send(&stateless).await;
        assert_eq!(conn.recv().await["result"]["content"][0]["text"], "Accept");
    }

    #[tokio::test]
    async fn a_result_with_only_a_state_asks_for_a_retry() {
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        let later = ask(&mut conn, 1, "state_only").await;
        assert!(later["result"]["inputRequests"].is_null(), "{later}");
        conn.send(&retry(2, "state_only", &later, false)).await;
        assert_eq!(conn.recv().await["result"]["content"][0]["text"], "later");
    }

    /// Return a legacy call of the tool `name`.
    fn legacy_call(id: i64, name: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name}})
    }

    /// Run the legacy handshake.
    async fn initialize(conn: &mut WireConnection) {
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {"elicitation": {}},
                "clientInfo": {"name": "wire", "version": "1"}
            }
        }))
        .await;
        assert_eq!(conn.recv().await["id"], 0);
    }

    #[tokio::test]
    async fn a_cancellation_ends_a_legacy_ask_without_a_deadline() {
        let (server, mut events) = Waiting::new();
        let mut conn = server.connect().await;
        initialize(&mut conn).await;
        conn.send(&legacy_call(1, "ask_forever")).await;
        let asked = conn.recv().await;
        assert_eq!(asked["method"], "elicitation/create", "{asked}");
        conn.send(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}
        }))
        .await;
        let seen = timeout(STEP, events.recv()).await.expect("the ask ends");
        assert_eq!(seen.unwrap(), "cancelled");
        // The client can close its form.
        let withdrawn = conn.recv().await;
        assert_eq!(withdrawn["method"], "notifications/cancelled");
        assert_eq!(withdrawn["params"]["requestId"], asked["id"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_legacy_ask_over_the_frame_limit_fails_at_once() {
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        initialize(&mut conn).await;
        conn.send(&legacy_call(1, "ask_large")).await;
        let done = conn.recv().await;
        let text = done["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("frame maximum"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_legacy_person_has_time_for_an_explicit_form() {
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        initialize(&mut conn).await;
        conn.send(&legacy_call(1, "explicit")).await;
        let asked = conn.recv().await;
        sleep(Duration::from_secs(50 * 60)).await;
        conn.send(&json!({
            "jsonrpc": "2.0", "id": asked["id"], "result": {"action": "accept", "content": {}}
        }))
        .await;
        let done = conn.recv().await;
        assert_eq!(done["result"]["content"][0]["text"], "Accept", "{done}");
    }

    /// A client whose person never answers.
    struct Absent;

    #[async_trait]
    impl ClientHandler for Absent {
        async fn elicit(
            &self,
            _ctx: &ClientCtx,
            _params: ElicitRequestParams,
        ) -> Result<ElicitResult> {
            pending().await
        }
    }

    #[tokio::test]
    async fn a_cancellation_ends_an_in_process_ask() {
        let host = ServerCtx::in_process(mpsc::channel(8).0, Absent);
        let cancel = CancellationToken::new();
        let ctx = host.for_request(RequestId::Number(1), cancel.clone());
        let (answer, ()) = timeout(STEP, async {
            tokio::join!(ctx.elicit_with_timeout(form(), Duration::ZERO), async {
                yield_now().await;
                cancel.cancel();
            })
        })
        .await
        .expect("the ask ends");
        assert_eq!(outcome(answer), "cancelled");
    }

    /// A client that accepts each elicitation.
    struct Accepting;

    #[async_trait]
    impl ClientHandler for Accepting {
        async fn elicit(
            &self,
            _ctx: &ClientCtx,
            _params: ElicitRequestParams,
        ) -> Result<ElicitResult> {
            Ok(ElicitResult::accept([]))
        }
    }

    #[tokio::test]
    async fn an_in_process_client_answers_in_both_eras() {
        let (server, _events) = Waiting::new();
        let host = ServerCtx::in_process(mpsc::channel(8).0, Accepting);
        let modern = tmcp::RequestContext::modern(
            ProtocolVersion::V2026_07_28,
            ClientCapabilities::default().with_elicitation(),
        );
        for (number, tool) in (1..).zip(["ask", "explicit"]) {
            let ctx = host.for_request(RequestId::Number(number), CancellationToken::new());
            for ctx in [ctx.clone(), ctx.with_request_context(modern.clone())] {
                let result: CallToolResult =
                    handle_request(&server, &ctx, ClientRequest::call_tool(tool, None))
                        .await
                        .unwrap_or_else(|error| panic!("{tool} {:?}: {error:?}", ctx.era()));
                assert_eq!(result.text(), Some("Accept"), "{tool} {:?}", ctx.era());
            }
        }
    }
    /// Return the answer to a retry of the `explicit` tool that reaches
    /// another instance than its first call, where `server` makes both.
    async fn answer_elsewhere(server: impl Fn() -> Server) -> Value {
        let mut first = WireConnection::start_server(server()).await.expect("start");
        let asked = ask(&mut first, 1, "explicit").await;
        let mut second = WireConnection::start_server(server()).await.expect("start");
        second.send(&retry(2, "explicit", &asked, true)).await;
        second.recv().await
    }

    #[tokio::test]
    async fn instances_with_one_key_accept_the_state_of_each_other() {
        let (handler, _events) = Waiting::new();
        let server = move || {
            let handler = handler.clone();
            Server::new(move || handler.clone())
        };
        let done = answer_elsewhere(|| server().with_state_key([7; 32])).await;
        assert_eq!(done["result"]["content"][0]["text"], "Accept", "{done}");
        let refused = answer_elsewhere(server).await;
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }

    #[tokio::test]
    async fn a_client_can_leave_a_bounded_number_of_asks_open() {
        let (server, _events) = Waiting::new();
        let mut conn = server.connect().await;
        let first = ask(&mut conn, 1, "ask_forever").await;
        for id in 2..=256 {
            let _asked = ask(&mut conn, id, "ask_forever").await;
        }
        conn.send(&call(257, "ask", &json!({"elicitation": {}})))
            .await;
        let refused = conn.recv().await;
        assert_eq!(refused["error"]["code"], -32603, "{refused}");

        // A finished handler makes room for another one.
        conn.send(&retry(258, "ask_forever", &first, true)).await;
        assert_eq!(conn.recv().await["result"]["content"][0]["text"], "Accept");
        let _asked = ask(&mut conn, 259, "ask").await;
    }
}
