//! Client input in both eras: held handlers and explicit input-required
//! results, over an in-memory stream.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Client, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx,
        ServerHandle, ServerHandler, ToolResult, mcp_server,
        schema::{
            CallToolResponse, CallToolResult, ClientCapabilities, CreateMessageParams,
            CreateMessageResult, ElicitRequestParams, ElicitResult, ElicitSchema, ElicitValue,
            InputRequiredResult, ListRootsResult, ServerDescription, SupportedProtocolVersions,
        },
        testutils::{WireConnection, make_duplex_pair},
    };
    use tokio::{
        sync::mpsc,
        time::{Instant, timeout},
    };

    /// A form that asks for a name.
    fn name_form() -> ElicitRequestParams {
        ElicitRequestParams::form("What is your name?", ElicitSchema::new())
    }

    /// Return the name in an elicitation result.
    fn name_of(result: &ElicitResult) -> String {
        match result
            .content
            .as_ref()
            .and_then(|content| content.get("name"))
        {
            Some(ElicitValue::String(name)) => name.clone(),
            _ => "nobody".to_owned(),
        }
    }

    /// A server whose tools ask for client input in each way.
    struct AskingServer {
        /// Where a tool reports an outcome that no request receives.
        dropped: Option<mpsc::UnboundedSender<String>>,
    }

    #[async_trait]
    impl ServerHandler for AskingServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("asking-server").with_tools())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            let text = match name.as_str() {
                // Held handler: the ask waits for the answer.
                "greet" => {
                    let answer = ctx.elicit(name_form()).await?;
                    ctx.send_progress("greeting");
                    format!("Hello, {}", name_of(&answer))
                }
                "sample_and_roots" => {
                    let params: CreateMessageParams = serde_json::from_value(json!({
                        "messages": [{"role": "user", "content": {"type": "text", "text": "2+2?"}}],
                        "maxTokens": 10
                    }))
                    .unwrap();
                    let sample = ctx.create_message(params).await?;
                    let roots = ctx.list_roots().await?;
                    format!("{} with {} roots", sample.model, roots.roots.len())
                }
                // Explicit input-required result: the handler runs again.
                "explicit" => match ctx.input::<ElicitResult>("name")? {
                    Some(answer) => {
                        let state = ctx.input_state::<String>()?;
                        format!("Hi, {} ({})", name_of(&answer), state.unwrap_or_default())
                    }
                    None => {
                        return Err(InputRequiredResult::new()
                            .elicit("name", name_form())
                            .with_state(&"step-1")?
                            .into());
                    }
                },
                "abandoned" => {
                    let outcome = ctx
                        .elicit_with_timeout(name_form(), Duration::from_secs(5))
                        .await;
                    let report = match outcome {
                        Err(Error::Timeout { .. }) => "timed out".to_owned(),
                        other => format!("{other:?}"),
                    };
                    if let Some(dropped) = &self.dropped {
                        drop(dropped.send(report));
                    }
                    "unreachable".to_owned()
                }
                other => return Err(Error::ToolNotFound(other.to_owned())),
            };
            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content(text),
            ))
        }
    }

    /// A server whose tools ask for client input and return a `ToolResult`.
    struct AskingTools;

    #[mcp_server]
    impl AskingTools {
        #[tool]
        async fn greet(&self, ctx: &ServerCtx) -> ToolResult<CallToolResult> {
            let answer = ctx.elicit(name_form()).await?;
            Ok(CallToolResult::new().with_text_content(format!("Hello, {}", name_of(&answer))))
        }

        #[tool]
        async fn explicit(&self, ctx: &ServerCtx) -> ToolResult {
            let Some(answer) = ctx.input::<ElicitResult>("name")? else {
                Err(InputRequiredResult::new()
                    .elicit("name", name_form())
                    .with_state(&"step-1")?)?
            };
            let state = ctx.input_state::<String>()?.unwrap_or_default();
            Ok(CallToolResult::new()
                .with_text_content(format!("Hi, {} ({state})", name_of(&answer))))
        }
    }

    /// A client that answers each kind of input request.
    struct Answering;

    #[async_trait]
    impl ClientHandler for Answering {
        async fn elicit(
            &self,
            _ctx: &ClientCtx,
            _params: ElicitRequestParams,
        ) -> Result<ElicitResult> {
            Ok(serde_json::from_value(json!({
                "action": "accept",
                "content": {"name": "octocat"}
            }))
            .unwrap())
        }

        async fn create_message(
            &self,
            _ctx: &ClientCtx,
            _params: CreateMessageParams,
        ) -> Result<CreateMessageResult> {
            Ok(serde_json::from_value(json!({
                "role": "assistant",
                "content": {"type": "text", "text": "4"},
                "model": "test-model"
            }))
            .unwrap())
        }

        async fn list_roots(&self, _ctx: &ClientCtx) -> Result<ListRootsResult> {
            Ok(serde_json::from_value(json!({"roots": [{"uri": "file:///project"}]})).unwrap())
        }
    }

    /// The capabilities of a client that answers every input request.
    fn all_input() -> ClientCapabilities {
        ClientCapabilities::default()
            .with_elicitation()
            .with_sampling()
            .with_roots()
    }

    /// A server whose tool is ready some time after its start, and sends the
    /// client away with a state until then.
    struct Later(Instant);

    #[async_trait]
    impl ServerHandler for Later {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("later").with_tools())
        }

        async fn call_tool(
            &self,
            _ctx: &ServerCtx,
            _name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            if self.0.elapsed() < Duration::from_secs(5) {
                return Err(InputRequiredResult::new().with_state(&"later")?.into());
            }
            Ok(CallToolResult::new().with_text_content("ready").into())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_result_with_only_a_state_leaves_the_server_time() {
        for versions in [
            SupportedProtocolVersions::modern_only(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let server = Server::new(|| Later(Instant::now()));
            let (client, _server) = connect_to(server, versions).await;
            let result = client.call_tool("wait", Arguments::new()).await.unwrap();
            assert_eq!(result.text(), Some("ready"));
        }
    }

    /// A server whose tool reports each run, and is never ready.
    struct Never(mpsc::UnboundedSender<()>);

    #[async_trait]
    impl ServerHandler for Never {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("never").with_tools())
        }

        async fn call_tool(
            &self,
            _ctx: &ServerCtx,
            _name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            self.0.send(()).expect("the test listens");
            Err(InputRequiredResult::new().with_state(&"later")?.into())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_request_with_only_a_state_does_not_run_again() {
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let mut conn = WireConnection::start(move || Never(runs_tx.clone()))
            .await
            .expect("start server");
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "wire", "version": "1"}
            }
        }))
        .await;
        assert_eq!(conn.recv().await["id"], 0);
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "wait"}
        }))
        .await;
        runs.recv().await.expect("the first run");
        conn.send(&json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}
        }))
        .await;
        // The clock is virtual, and jumps past each pause between two runs.
        timeout(Duration::from_secs(60), runs.recv())
            .await
            .expect_err("no second run");
    }

    /// Connect an answering client of `versions` to an asking server of the
    /// dual-era set.
    async fn connect(versions: SupportedProtocolVersions) -> (Client<Answering>, ServerHandle) {
        connect_to(Server::new(|| AskingServer { dropped: None }), versions).await
    }

    /// Connect an answering client of `versions` to `server`, with the
    /// dual-era set.
    async fn connect_to(
        server: Server,
        versions: SupportedProtocolVersions,
    ) -> (Client<Answering>, ServerHandle) {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let server = ServerHandle::from_stream(server, server_reader, server_writer)
            .await
            .expect("start server");
        let mut client = Client::new("input-client", "1.0.0")
            .with_capabilities(all_input())
            .with_handler(Answering)
            .with_protocol_versions(versions);
        client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        (client, server)
    }

    #[tokio::test]
    async fn held_handlers_work_in_both_eras() {
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let (client, _server) = connect(versions).await;
            let greeting = client.call_tool("greet", json!({})).await.expect("greet");
            assert_eq!(greeting.text(), Some("Hello, octocat"));
            let both = client
                .call_tool("sample_and_roots", json!({}))
                .await
                .expect("sample");
            assert_eq!(both.text(), Some("test-model with 1 roots"));
        }
    }

    #[tokio::test]
    async fn explicit_input_works_in_both_eras() {
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let (client, _server) = connect(versions).await;
            let result = client
                .call_tool("explicit", json!({}))
                .await
                .expect("explicit");
            assert_eq!(result.text(), Some("Hi, octocat (step-1)"));
        }
    }

    #[tokio::test]
    async fn a_tool_result_keeps_the_request_for_input() {
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let (client, _server) = connect_to(Server::new(|| AskingTools), versions).await;
            for (tool, text) in [
                ("greet", "Hello, octocat"),
                ("explicit", "Hi, octocat (step-1)"),
            ] {
                let result = client.call_tool(tool, json!({})).await.expect(tool);
                assert_eq!(result.text(), Some(text));
            }
        }
    }

    #[tokio::test]
    async fn a_tool_result_keeps_a_missing_capability() {
        let server = Server::new(|| AskingTools);
        let mut conn = WireConnection::start_server(server).await.expect("start");
        call(&mut conn, 1, json!({}), json!({})).await;
        let refused = conn.recv().await;
        assert_eq!(refused["error"]["code"], -32021, "{refused}");
    }

    /// Start a modern wire connection to an asking server.
    async fn wire(dropped: Option<mpsc::UnboundedSender<String>>) -> WireConnection {
        WireConnection::start_server(Server::new(move || AskingServer {
            dropped: dropped.clone(),
        }))
        .await
        .expect("start server")
    }

    /// Send a modern `tools/call` with extra params.
    async fn call(conn: &mut WireConnection, id: i64, capabilities: Value, extra: Value) {
        let mut params = json!({
            "name": "greet",
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": capabilities
            }
        });
        for (key, value) in extra.as_object().unwrap() {
            if key == "_meta" {
                params["_meta"]
                    .as_object_mut()
                    .unwrap()
                    .extend(value.as_object().unwrap().clone());
            } else {
                params[key] = value.clone();
            }
        }
        conn.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params}))
            .await;
    }

    #[tokio::test]
    async fn the_wire_carries_input_requests_and_sealed_state() {
        let mut conn = wire(None).await;
        call(&mut conn, 1, json!({"elicitation": {}}), json!({})).await;
        let first = conn.recv().await;
        let result = &first["result"];
        assert_eq!(result["resultType"], "input_required");
        let (key, request) = result["inputRequests"]
            .as_object()
            .unwrap()
            .iter()
            .next()
            .unwrap();
        assert_eq!(request["method"], "elicitation/create");
        let state = result["requestState"].as_str().unwrap().to_owned();
        assert!(state.contains('.'), "a payload and its tag: {state}");

        // A retry without the answer asks again.
        call(
            &mut conn,
            2,
            json!({"elicitation": {}}),
            json!({"requestState": state}),
        )
        .await;
        let again = conn.recv().await;
        assert_eq!(again["result"]["resultType"], "input_required");
        let state = again["result"]["requestState"].as_str().unwrap().to_owned();

        // The answered retry resumes the handler, and its progress follows the
        // retry's token.
        call(
            &mut conn,
            3,
            json!({"elicitation": {}}),
            json!({
                "inputResponses": {key.clone(): {"action": "accept", "content": {"name": "wire"}}},
                "requestState": state,
                "_meta": {"progressToken": "p3"}
            }),
        )
        .await;
        let progress = conn.recv().await;
        assert_eq!(progress["method"], "notifications/progress");
        assert_eq!(progress["params"]["progressToken"], "p3");
        let done = conn.recv().await;
        assert_eq!(done["id"], 3);
        assert_eq!(done["result"]["content"][0]["text"], "Hello, wire");
        assert_eq!(done["result"]["resultType"], "complete");
    }

    #[tokio::test]
    async fn tampered_state_and_missing_capabilities_are_refused() {
        let mut conn = wire(None).await;
        call(
            &mut conn,
            1,
            json!({"elicitation": {}}),
            json!({"requestState": "forged.tag"}),
        )
        .await;
        assert_eq!(conn.recv().await["error"]["code"], -32602);

        call(&mut conn, 2, json!({}), json!({})).await;
        let refused = conn.recv().await;
        assert_eq!(refused["error"]["code"], -32021);
        assert!(refused["error"]["data"]["requiredCapabilities"]["elicitation"].is_object());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_without_a_retry_times_out_in_the_handler() {
        let (dropped_tx, mut dropped_rx) = mpsc::unbounded_channel();
        let mut conn = wire(Some(dropped_tx)).await;
        let mut params = json!({});
        params["name"] = json!("abandoned");
        call(&mut conn, 1, json!({"elicitation": {}}), params).await;
        let first = conn.recv().await;
        assert_eq!(first["result"]["resultType"], "input_required");
        assert_eq!(dropped_rx.recv().await.as_deref(), Some("timed out"));
    }
}
