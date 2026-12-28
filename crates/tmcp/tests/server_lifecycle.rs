//! The life of a server connection on the wire: callbacks, notifications of a
//! request, panics, and the end of the connection.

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
        Arguments, Error, Result, Server, ServerCtx, ServerHandle, ServerHandler,
        schema::{
            CallToolResponse, CallToolResult, ClientNotification, Era, LoggingLevel, ProgressToken,
            ServerDescription, ServerNotification,
        },
        testutils::WireConnection,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, duplex},
        sync::{Notify, mpsc},
        time::timeout,
    };

    /// The longest that a step of a test may take.
    const STEP: Duration = Duration::from_secs(5);

    /// What a tool of the server does.
    type Tool = dyn Fn(ServerCtx, String) -> Result<String> + Send + Sync;

    /// A server that reports its callbacks, and whose tools run a closure.
    #[derive(Clone)]
    struct Probe {
        /// Runs a tool call.
        tool: Arc<Tool>,
        /// Whether `on_connect` fails.
        refuses: bool,
        /// Whether the server declares the `logging` capability.
        logging: bool,
        /// Whether `on_connect` and `notification` ask for the roots.
        asks: bool,
        /// The context of `on_connect`.
        connected: Arc<Mutex<Option<ServerCtx>>>,
        /// The events that the callbacks report.
        events: mpsc::UnboundedSender<String>,
    }

    impl Probe {
        /// Return a server with `tool`, and the events of its callbacks.
        fn new(
            tool: impl Fn(ServerCtx, String) -> Result<String> + Send + Sync + 'static,
        ) -> (Self, mpsc::UnboundedReceiver<String>) {
            let (events, received) = mpsc::unbounded_channel();
            let probe = Self {
                tool: Arc::new(tool),
                refuses: false,
                logging: true,
                asks: false,
                connected: Arc::default(),
                events,
            };
            (probe, received)
        }

        /// Connect a wire client.
        async fn connect(&self) -> WireConnection {
            let probe = self.clone();
            WireConnection::start_server(Server::new(move || probe.clone()))
                .await
                .expect("start server")
        }

        /// Report the outcome of a request for the roots.
        async fn ask(&self, event: &str, ctx: &ServerCtx) {
            if self.asks {
                let outcome = match ctx.list_roots().await {
                    Ok(roots) => format!("{} roots", roots.roots.len()),
                    Err(Error::InputNotAllowed { method }) => format!("{method} not allowed"),
                    Err(error) => format!("{error:?}"),
                };
                drop(self.events.send(format!("{event}: {outcome}")));
            }
        }
    }

    #[async_trait]
    impl ServerHandler for Probe {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            let connected = self.connected.lock().unwrap().is_some();
            let description = ServerDescription::new("probe")
                .with_tools_list_changed()
                .with_instructions(format!("connected: {connected}"));
            Ok(if self.logging {
                description.with_logging()
            } else {
                description
            })
        }

        async fn on_connect(&self, ctx: &ServerCtx, _remote_addr: &str) -> Result<()> {
            drop(self.events.send(format!(
                "connect: {:?} legacy={} roots={}",
                ctx.era(),
                ctx.legacy().is_some(),
                ctx.client_capabilities()
                    .is_some_and(|capabilities| capabilities.roots.is_some()),
            )));
            *self.connected.lock().unwrap() = Some(ctx.clone());
            self.ask("connect", ctx).await;
            if self.refuses {
                return Err(Error::InternalError("go away".to_owned()));
            }
            Ok(())
        }

        async fn on_shutdown(&self) -> Result<()> {
            drop(self.events.send("shutdown".to_owned()));
            Ok(())
        }

        async fn notification(
            &self,
            ctx: &ServerCtx,
            notification: ClientNotification,
        ) -> Result<()> {
            if matches!(notification, ClientNotification::RootsListChanged { .. }) {
                self.ask("changed", ctx).await;
            }
            Ok(())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            match name.as_str() {
                "until_cancelled" => ctx.cancelled().await,
                "endless" => pending().await,
                _ => {}
            }
            let text = (self.tool)(ctx.clone(), name)?;
            Ok(CallToolResult::new().with_text_content(text).into())
        }
    }

    /// Return a modern `tools/call` with the extra `_meta` of the test.
    fn modern_call(id: i64, name: &str, meta: &Value) -> Value {
        let mut request = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {"roots": {}}
            }}
        });
        request["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        request
    }

    /// Return a legacy `tools/call`.
    fn legacy_call(id: i64, name: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name}})
    }

    /// Return the legacy `initialize` request, with the ID 0.
    fn initialize() -> Value {
        json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {"roots": {}},
                "clientInfo": {"name": "wire", "version": "1"}
            }
        })
    }

    /// Return the answer of a client with one root to `request`.
    fn one_root(request: &Value) -> Value {
        assert_eq!(request["method"], "roots/list", "{request}");
        json!({
            "jsonrpc": "2.0", "id": request["id"],
            "result": {"roots": [{"uri": "file:///project"}]}
        })
    }

    #[tokio::test]
    async fn a_raw_log_notification_needs_a_log_level_and_the_capability() {
        let (mut probe, _events) = Probe::new(|ctx, _| {
            ctx.notify(ServerNotification::logging_message(
                LoggingLevel::Info,
                None,
                json!("logged"),
            ))?;
            Ok("done".to_owned())
        });
        for (logging, level, logged) in [
            (true, None, false),
            (true, Some("error"), false),
            (true, Some("info"), true),
            (false, Some("info"), false),
        ] {
            probe.logging = logging;
            let mut conn = probe.connect().await;
            let meta = level.map_or(
                json!({}),
                |level| json!({"io.modelcontextprotocol/logLevel": level}),
            );
            conn.send(&modern_call(1, "log", &meta)).await;
            let first = conn.recv().await;
            assert_eq!(
                first["method"] == "notifications/message",
                logged,
                "logging={logging} level={level:?}: {first}"
            );
        }
    }

    #[tokio::test]
    async fn a_modern_connection_sends_no_log_or_cancellation_of_the_server() {
        let (probe, _events) = Probe::new(|ctx, _| {
            ctx.notify(ServerNotification::cancelled(
                ctx.request_id().cloned(),
                None,
            ))?;
            ctx.notify(ServerNotification::elicitation_complete("e"))?;
            Ok("done".to_owned())
        });
        let mut conn = probe.connect().await;
        conn.server
            .send_server_notification(&ServerNotification::logging_message(
                LoggingLevel::Error,
                None,
                json!("for nobody"),
            ));
        conn.send(&modern_call(1, "cancel", &json!({}))).await;
        assert_eq!(conn.recv().await["id"], 1);
    }

    #[tokio::test]
    async fn progress_and_logs_stop_when_the_request_ends() {
        let kept = Arc::new(Mutex::new(None::<ServerCtx>));
        let (probe, _events) = Probe::new({
            let kept = Arc::clone(&kept);
            move |ctx, name| {
                let report = |ctx: &ServerCtx| {
                    ctx.send_progress("late");
                    ctx.send_log(LoggingLevel::Error, "late").unwrap();
                };
                match name.as_str() {
                    "keep" => *kept.lock().unwrap() = Some(ctx),
                    "late" => report(kept.lock().unwrap().as_ref().unwrap()),
                    _ => report(&ctx),
                }
                Ok(name)
            }
        });
        let mut conn = probe.connect().await;
        let meta = json!({"progressToken": "p", "io.modelcontextprotocol/logLevel": "debug"});
        // The context of an answered request sends nothing more.
        conn.send(&modern_call(1, "keep", &meta)).await;
        assert_eq!(conn.recv().await["id"], 1);
        conn.send(&modern_call(2, "late", &json!({}))).await;
        assert_eq!(conn.recv().await["id"], 2);
        // Nor does a cancelled request whose handler goes on.
        conn.send(&modern_call(3, "until_cancelled", &meta)).await;
        conn.send(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 3}
        }))
        .await;
        conn.send(&modern_call(4, "late", &json!({}))).await;
        assert_eq!(conn.recv().await["id"], 4);
    }

    #[tokio::test]
    async fn on_connect_sees_the_client_in_both_eras() {
        let (mut probe, mut events) = Probe::new(|_, name| Ok(name));
        probe.asks = true;

        let mut conn = probe.connect().await;
        conn.send(&modern_call(1, "a", &json!({}))).await;
        // A modern server writes no request to its client.
        assert_eq!(conn.recv().await["id"], 1);
        assert_eq!(
            events.recv().await.unwrap(),
            format!("connect: {:?} legacy=false roots=true", Era::Modern)
        );
        assert_eq!(
            events.recv().await.unwrap(),
            "connect: roots/list not allowed"
        );
        conn.send(&json!({"jsonrpc": "2.0", "method": "notifications/roots/list_changed"}))
            .await;
        assert_eq!(
            events.recv().await.unwrap(),
            "changed: roots/list not allowed"
        );

        let mut conn = probe.connect().await;
        conn.send(&initialize()).await;
        let request = conn.recv().await;
        conn.send(&one_root(&request)).await;
        assert_eq!(conn.recv().await["id"], 0);
        assert_eq!(
            events.recv().await.unwrap(),
            format!("connect: {:?} legacy=true roots=true", Era::Legacy)
        );
        assert_eq!(events.recv().await.unwrap(), "connect: 1 roots");
    }

    #[tokio::test]
    async fn on_connect_runs_before_describe_in_both_eras() {
        let mut discover = modern_call(0, "a", &json!({}));
        discover["method"] = json!("server/discover");
        for request in [initialize(), discover] {
            let (probe, _events) = Probe::new(|_, name| Ok(name));
            let mut conn = probe.connect().await;
            conn.send(&request).await;
            let described = conn.recv().await;
            assert_eq!(
                described["result"]["instructions"], "connected: true",
                "{described}"
            );
        }
    }

    #[tokio::test]
    async fn the_context_of_on_connect_outlives_its_request() {
        let report = |ctx: &ServerCtx| {
            let token = ProgressToken::String("p".to_owned());
            let progress = ServerNotification::progress(token, 1.0, None, None);
            ctx.send_log(LoggingLevel::Error, "late").unwrap();
            ctx.notify(progress.clone()).ok();
            if let Some(legacy) = ctx.legacy() {
                let log = json!("outside a request");
                let log = ServerNotification::logging_message(LoggingLevel::Error, None, log);
                legacy.notify(&log).unwrap();
                legacy.notify(&progress).unwrap();
            }
        };
        let level = json!({"io.modelcontextprotocol/logLevel": "debug"});
        for (first, second, sent) in [
            (modern_call(0, "a", &level), modern_call(1, "a", &level), 0),
            (initialize(), legacy_call(1, "a"), 2),
        ] {
            let (probe, _events) = Probe::new(|_, name| Ok(name));
            let mut conn = probe.connect().await;
            conn.send(&first).await;
            assert_eq!(conn.recv().await["id"], 0);
            report(probe.connected.lock().unwrap().as_ref().unwrap());
            conn.send(&second).await;
            let mut messages = Vec::new();
            loop {
                let message = conn.recv().await;
                if message["id"] == 1 {
                    break;
                }
                messages.push(message);
            }
            assert_eq!(messages.len(), sent, "{messages:?}");
            if let [log, progress] = messages.as_slice() {
                assert_eq!(log["params"]["data"], "outside a request");
                assert_eq!(progress["params"]["progressToken"], "p");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_aborts_the_handlers_that_go_on() {
        for legacy in [false, true] {
            let (probe, mut events) = Probe::new(|_, name| Ok(name));
            let mut conn = probe.connect().await;
            drop(probe);
            let call = if legacy {
                conn.send(&initialize()).await;
                conn.recv().await;
                legacy_call(1, "endless")
            } else {
                modern_call(1, "endless", &json!({}))
            };
            conn.send(&call).await;
            assert!(events.recv().await.unwrap().starts_with("connect"));
            conn.server.stop().await.expect("stop");
            assert_eq!(events.recv().await.unwrap(), "shutdown");
            // The end of the events shows that nothing holds the handler.
            let end = timeout(STEP, events.recv()).await.expect("the end");
            assert_eq!(end, None, "legacy: {legacy}");
        }
    }

    #[tokio::test]
    async fn a_message_over_the_frame_limit_fails_alone() {
        let large = || "x".repeat(65 * 1024 * 1024);
        let (probe, _events) = Probe::new(move |_, name| match name.as_str() {
            "result" => Ok(large()),
            "error" => Err(Error::InternalError(large())),
            _ => Ok("x".to_owned()),
        });
        let mut conn = probe.connect().await;
        for (id, name) in [(1, "result"), (2, "error")] {
            conn.send(&modern_call(id, name, &json!({}))).await;
            let refused = conn.recv().await;
            assert_eq!(refused["id"], id);
            assert_eq!(refused["error"]["code"], -32603, "{refused}");
        }
        conn.send(&modern_call(3, "small", &json!({}))).await;
        assert_eq!(conn.recv().await["result"]["content"][0]["text"], "x");
    }

    #[tokio::test]
    async fn a_list_change_survives_a_burst_of_logs() {
        let (probe, _events) = Probe::new(|ctx, name| {
            // The tool does not yield, so the queue of the writer fills.
            let full = (0..1000).any(|number| ctx.send_log(LoggingLevel::Error, number).is_err());
            assert!(full);
            for _ in 0..2 {
                ctx.notify(ServerNotification::tool_list_changed())?;
            }
            Ok(name)
        });
        let mut conn = probe.connect().await;
        conn.send(&initialize()).await;
        conn.recv().await;
        conn.send(&legacy_call(1, "burst")).await;
        let mut changes = 0;
        loop {
            let message = conn.recv().await;
            match message["method"].as_str() {
                Some("notifications/tools/list_changed") => changes += 1,
                Some("notifications/message") => {}
                _ => break,
            }
        }
        assert_eq!(changes, 1);
    }

    #[tokio::test]
    async fn raw_progress_needs_the_token_of_the_request_and_rises() {
        let (probe, _events) = Probe::new(|ctx, _| {
            let progress = |token: &str, value| {
                let token = ProgressToken::String(token.to_owned());
                let sent = ctx.notify(ServerNotification::progress(token, value, None, None));
                sent.is_ok()
            };
            let mut sent = vec![
                progress("p", 0.0),
                progress("other", 1.0),
                progress("p", 2.5),
                progress("p", 2.5),
            ];
            ctx.send_progress("counted");
            sent.push(progress("p", 3.0));
            Ok(format!("{sent:?}"))
        });
        let mut conn = probe.connect().await;
        conn.send(&modern_call(1, "a", &json!({"progressToken": "p"})))
            .await;
        for value in [0.0, 2.5, 3.5] {
            let progress = conn.recv().await;
            assert_eq!(progress["params"]["progress"], value, "{progress}");
        }
        let done = conn.recv().await;
        assert_eq!(
            done["result"]["content"][0]["text"], "[true, false, true, false, false]",
            "{done}"
        );
    }

    #[tokio::test]
    async fn a_modern_server_serves_only_what_it_advertises() {
        let (probe, _events) = Probe::new(|_, name| Ok(name));
        let mut conn = probe.connect().await;
        for (method, served) in [
            ("tools/list", true),
            ("prompts/list", false),
            ("prompts/get", false),
            ("resources/list", false),
            ("resources/templates/list", false),
            ("resources/read", false),
            ("completion/complete", false),
            ("tasks/get", false),
        ] {
            let mut request = modern_call(1, "a", &json!({}));
            request["method"] = json!(method);
            conn.send(&request).await;
            let response = conn.recv().await;
            let refused = response["error"]["code"] == -32601;
            assert_eq!(refused, !served, "{method}: {response}");
        }
    }

    #[tokio::test]
    async fn a_notification_callback_can_ask_the_client() {
        let (mut probe, mut events) = Probe::new(|_, name| Ok(name));
        probe.asks = true;
        let mut conn = probe.connect().await;
        conn.send(&initialize()).await;
        let request = conn.recv().await;
        conn.send(&one_root(&request)).await;
        assert_eq!(conn.recv().await["id"], 0);
        conn.send(&json!({"jsonrpc": "2.0", "method": "notifications/roots/list_changed"}))
            .await;
        let request = conn.recv().await;
        // The connection serves other requests while the callback waits.
        conn.send(&legacy_call(1, "meanwhile")).await;
        assert_eq!(conn.recv().await["id"], 1);
        conn.send(&one_root(&request)).await;
        loop {
            let event = timeout(STEP, events.recv()).await.expect("event").unwrap();
            if event.starts_with("changed") {
                assert_eq!(event, "changed: 1 roots");
                break;
            }
        }
    }

    #[tokio::test]
    async fn a_failed_on_connect_answers_the_request_and_closes() {
        for request in [initialize(), modern_call(0, "a", &json!({}))] {
            let (mut probe, mut events) = Probe::new(|_, name| Ok(name));
            probe.refuses = true;
            let mut conn = probe.connect().await;
            conn.send(&request).await;
            let refused = conn.recv().await;
            assert_eq!(refused["id"], 0);
            assert_eq!(refused["error"]["code"], -32603, "{refused}");
            timeout(STEP, conn.server.join())
                .await
                .expect("the connection closes")
                .expect("join");
            assert!(events.recv().await.unwrap().starts_with("connect"));
            assert_eq!(events.recv().await.unwrap(), "shutdown");
        }
    }

    /// Start `probe` on pipes of `buffer` bytes, and return its handle and the
    /// client ends.
    async fn pipes(
        probe: &Probe,
        buffer: usize,
    ) -> (ServerHandle, DuplexStream, Lines<BufReader<DuplexStream>>) {
        let (server_reader, writer) = duplex(buffer);
        let (reader, server_writer) = duplex(buffer);
        let probe = probe.clone();
        let server = ServerHandle::from_stream(
            Server::new(move || probe.clone()),
            server_reader,
            server_writer,
        )
        .await
        .expect("start server");
        (server, writer, BufReader::new(reader).lines())
    }

    #[tokio::test]
    async fn a_panic_answers_the_request_and_the_server_still_ends() {
        let (probe, _events) = Probe::new(|_, _| panic!("a tool panics"));
        let handshake = initialize().to_string();
        for (handshake, call) in [
            (None, modern_call(1, "panic", &json!({}))),
            (Some(handshake), legacy_call(1, "panic")),
        ] {
            let (server, mut writer, mut lines) = pipes(&probe, 64 * 1024).await;
            if let Some(handshake) = handshake {
                writer
                    .write_all(format!("{handshake}\n").as_bytes())
                    .await
                    .unwrap();
                lines.next_line().await.unwrap().unwrap();
            }
            writer
                .write_all(format!("{call}\n").as_bytes())
                .await
                .unwrap();
            let line = timeout(STEP, lines.next_line())
                .await
                .expect("a response")
                .unwrap()
                .unwrap();
            let response: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(response["id"], 1);
            assert_eq!(response["error"]["code"], -32603, "{response}");
            drop(writer);
            timeout(STEP, server.join())
                .await
                .expect("the server ends after EOF")
                .expect("join");
        }
    }

    #[tokio::test]
    async fn large_messages_in_both_directions_do_not_block_each_other() {
        const LARGE: usize = 1024 * 1024;
        let (probe, _events) = Probe::new(|_, _| Ok("x".repeat(LARGE)));
        let (_server, mut writer, mut lines) = pipes(&probe, 1024).await;
        let call = modern_call(1, "large", &json!({})).to_string();
        writer
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        // The client writes its next request in full before it reads.
        let name = "y".repeat(LARGE);
        let second = modern_call(2, &name, &json!({})).to_string();
        timeout(STEP, writer.write_all(format!("{second}\n").as_bytes()))
            .await
            .expect("the server reads while it writes")
            .unwrap();
        for _ in 0..2 {
            let line = timeout(STEP, lines.next_line())
                .await
                .expect("a response")
                .unwrap()
                .unwrap();
            assert!(line.len() > LARGE);
        }
    }

    #[tokio::test]
    async fn stopping_the_server_delivers_the_responses_of_ending_handlers() {
        /// A server whose tool ends when the connection closes.
        struct UntilClosed(Arc<Notify>);

        #[async_trait]
        impl ServerHandler for UntilClosed {
            async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
                Ok(ServerDescription::new("until-closed").with_tools())
            }

            async fn call_tool(
                &self,
                ctx: &ServerCtx,
                _name: String,
                _arguments: Option<Arguments>,
            ) -> Result<CallToolResponse> {
                self.0.notify_one();
                ctx.connection_closed().await;
                Ok(CallToolResult::new().with_text_content("closed").into())
            }
        }

        let started = Arc::new(Notify::new());
        let server = Server::new({
            let started = Arc::clone(&started);
            move || UntilClosed(Arc::clone(&started))
        });
        let (server_reader, mut writer) = duplex(4096);
        let (reader, server_writer) = duplex(4096);
        let server = ServerHandle::from_stream(server, server_reader, server_writer)
            .await
            .expect("start server");
        let call = modern_call(1, "wait", &json!({})).to_string();
        writer
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        started.notified().await;
        timeout(STEP, server.stop())
            .await
            .expect("stop")
            .expect("join");
        let line = BufReader::new(reader)
            .lines()
            .next_line()
            .await
            .unwrap()
            .expect("the response goes out before the end");
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["result"]["content"][0]["text"], "closed");
    }

    /// A server that answers custom requests with their metadata.
    struct Custom;

    #[async_trait]
    impl ServerHandler for Custom {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("custom"))
        }

        async fn custom_request(
            &self,
            ctx: &ServerCtx,
            _method: &str,
            _params: Option<Value>,
        ) -> Result<Value> {
            ctx.send_progress("started");
            Ok(json!({"trace": ctx.request_meta("com.example/trace")}))
        }
    }

    #[tokio::test]
    async fn a_custom_request_has_its_progress_and_metadata() {
        let mut conn = WireConnection::start(|| Custom).await.expect("start");
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "com.example/run",
            "params": {"_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "progressToken": "p1",
                "com.example/trace": "t1"
            }}
        }))
        .await;
        let progress = conn.recv().await;
        assert_eq!(progress["params"]["progressToken"], "p1", "{progress}");
        let done = conn.recv().await;
        assert_eq!(done["result"]["trace"], "t1", "{done}");
    }
}
