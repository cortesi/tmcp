//! The modern (2026-07-28) Streamable HTTP transport: stateless POSTs,
//! mirrored headers, JSON or SSE responses, and the era matrix over HTTP.

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use reqwest::Client as HttpClient;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Client, ClientCtx, ClientHandler, CustomRequest, Result, Server, ServerCtx,
        ServerHandle, ServerHandler,
        schema::{
            self, CallToolResponse, CallToolResult, ClientCapabilities, ElicitRequestParams,
            ElicitResult, ElicitSchema, ElicitValue, Era, ListToolsResult, LoggingLevel,
            ServerDescription, ServerNotification, SubscriptionFilter, SupportedProtocolVersions,
            Tool, ToolSchema,
        },
    };
    use tmcp_http::{ClientHttpExt, ServerHttpExt};
    use tokio::{sync::mpsc, time::timeout};

    /// A server whose tools log, ask for input, and change the tool list.
    #[derive(Default)]
    struct HttpServer {
        /// Where the `test/wait` custom method reports how it ended.
        events: Option<mpsc::UnboundedSender<&'static str>>,
    }

    #[async_trait]
    impl ServerHandler for HttpServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("modern-http")
                .with_version("1.0.0")
                .with_tools_list_changed()
                .with_logging())
        }

        async fn list_tools(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<schema::Cursor>,
        ) -> Result<ListToolsResult> {
            Ok(ListToolsResult::new().with_tools(vec![Tool::new("echo", ToolSchema::default())]))
        }

        async fn custom_request(
            &self,
            ctx: &ServerCtx,
            method: &str,
            _params: Option<Value>,
        ) -> Result<Value> {
            let (Some(events), "test/wait") = (&self.events, method) else {
                return Err(tmcp::Error::MethodNotFound(method.to_owned()));
            };
            events.send("started").ok();
            ctx.cancelled().await;
            events.send("cancelled").ok();
            Ok(json!({}))
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            let text = match name.as_str() {
                "log" => {
                    ctx.send_log(LoggingLevel::Error, "logged")?;
                    "logged".to_owned()
                }
                "greet" => {
                    let form = ElicitRequestParams::form("name?", ElicitSchema::new());
                    let answer = ctx.elicit(form).await?;
                    ctx.send_progress("greeting");
                    ctx.send_log(LoggingLevel::Error, "greeting")?;
                    match answer
                        .content
                        .and_then(|content| content.get("name").cloned())
                    {
                        Some(ElicitValue::String(name)) => format!("Hello, {name}"),
                        _ => "Hello".to_owned(),
                    }
                }
                "panic" => panic!("a tool panics"),
                "complete" => {
                    ctx.notify(ServerNotification::elicitation_complete("e"))?;
                    "complete".to_owned()
                }
                "change" => {
                    ctx.notify(ServerNotification::tool_list_changed())?;
                    "changed".to_owned()
                }
                _ => format!("{:?}", ctx.era()),
            };
            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content(text),
            ))
        }
    }

    /// A client that answers elicitation.
    struct Answering;

    #[async_trait]
    impl ClientHandler for Answering {
        async fn elicit(
            &self,
            _ctx: &ClientCtx,
            _params: ElicitRequestParams,
        ) -> Result<ElicitResult> {
            Ok(
                serde_json::from_value(json!({"action": "accept", "content": {"name": "http"}}))
                    .unwrap(),
            )
        }
    }

    /// Serve the HTTP test server with `versions`, and return its URL.
    async fn serve(versions: SupportedProtocolVersions) -> (ServerHandle, String) {
        serve_with(versions, None).await
    }

    /// Serve the HTTP test server with `versions` and `events`.
    async fn serve_with(
        versions: SupportedProtocolVersions,
        events: Option<mpsc::UnboundedSender<&'static str>>,
    ) -> (ServerHandle, String) {
        // A short keep-alive lets the server notice a closed stream at once.
        let handle = Server::new(move || HttpServer {
            events: events.clone(),
        })
        .with_protocol_versions(versions)
        .http("127.0.0.1:0")
        .with_keep_alive(Duration::from_millis(20))
        .serve()
        .await
        .expect("serve");
        let url = format!("http://{}", handle.bound_addr.as_ref().unwrap());
        (handle, url)
    }

    /// Connect a client of `versions` to `url`.
    async fn connect(url: &str, versions: SupportedProtocolVersions) -> Client<Answering> {
        let mut client = Client::new("http-client", "1.0.0")
            .with_capabilities(ClientCapabilities::default().with_elicitation())
            .with_handler(Answering)
            .with_protocol_versions(versions);
        client.connect_http(url).await.expect("connect");
        client
    }

    #[tokio::test]
    async fn clients_of_each_era_reach_a_dual_server() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        for (versions, era) in [
            (SupportedProtocolVersions::default(), Era::Modern),
            (SupportedProtocolVersions::legacy_only(), Era::Legacy),
        ] {
            let client = connect(&url, versions).await;
            assert_eq!(client.era(), Some(era));
            let tools = client.list_tools(None).await.expect("list");
            assert_eq!(tools.tools.len(), 1);
            let result = client.call_tool("era", json!({})).await.expect("call");
            assert_eq!(result.text(), Some(format!("{era:?}").as_str()));
            let greeting = client.call_tool("greet", json!({})).await.expect("greet");
            assert_eq!(greeting.text(), Some("Hello, http"));
        }
    }

    #[tokio::test]
    async fn a_dual_client_falls_back_to_a_legacy_http_server() {
        let (_server, url) = serve(SupportedProtocolVersions::legacy_only()).await;
        let client = connect(&url, SupportedProtocolVersions::default()).await;
        assert_eq!(client.era(), Some(Era::Legacy));
    }

    #[tokio::test]
    async fn subscriptions_stream_over_http() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let client = connect(&url, SupportedProtocolVersions::default()).await;
        let mut subscription = client
            .listen(SubscriptionFilter::default().with_tools_list_changed())
            .await
            .expect("listen");
        assert_eq!(subscription.accepted().tools_list_changed, Some(true));
        client.call_tool("change", json!({})).await.expect("change");
        assert!(matches!(
            subscription.next().await,
            Some(ServerNotification::ToolListChanged { .. })
        ));
    }

    /// Post a modern request with `headers`, and return its status, content
    /// type, and the messages of its body.
    async fn post(url: &str, body: &Value, headers: &[(&str, &str)]) -> (u16, String, Vec<Value>) {
        let mut request = HttpClient::new()
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.expect("post");
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let accel = response
            .headers()
            .get("X-Accel-Buffering")
            .map(|value| value.to_str().unwrap().to_owned());
        let text = response.text().await.expect("body");
        let messages = if content_type.starts_with("text/event-stream") {
            assert_eq!(accel.as_deref(), Some("no"));
            text.lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect()
        } else if text.is_empty() {
            Vec::new()
        } else {
            vec![serde_json::from_str(&text).unwrap()]
        };
        (status, content_type, messages)
    }

    /// Return a modern request body.
    fn request(method: &str, params: Value, version: &str) -> Value {
        let mut params = params;
        let meta = params
            .as_object_mut()
            .unwrap()
            .entry("_meta")
            .or_insert(json!({}));
        meta["io.modelcontextprotocol/protocolVersion"] = json!(version);
        meta["io.modelcontextprotocol/clientCapabilities"] = json!({});
        json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    }

    #[tokio::test]
    async fn the_server_checks_the_mirrored_headers() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let call = request("tools/call", json!({"name": "echo"}), "2026-07-28");
        let good = [
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "echo"),
        ];

        let (status, content_type, messages) = post(&url, &call, &good).await;
        assert_eq!(status, 200);
        assert!(content_type.starts_with("application/json"));
        assert_eq!(messages[0]["result"]["resultType"], "complete");

        let (status, _, messages) = post(&url, &call, &good[..2]).await;
        assert_eq!(status, 400);
        assert_eq!(messages[0]["error"]["code"], -32020);

        let wrong_name = [good[0], good[1], ("Mcp-Name", "other")];
        let (status, _, messages) = post(&url, &call, &wrong_name).await;
        assert_eq!(status, 400);
        assert_eq!(messages[0]["error"]["code"], -32020);

        let encoded = [good[0], good[1], ("Mcp-Name", "=?base64?ZWNobw==?=")];
        assert_eq!(post(&url, &call, &encoded).await.0, 200);

        let future = request("tools/list", json!({}), "2099-01-01");
        let (status, _, messages) = post(
            &url,
            &future,
            &[
                ("MCP-Protocol-Version", "2099-01-01"),
                ("Mcp-Method", "tools/list"),
            ],
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(messages[0]["error"]["code"], -32022);

        // The header must agree with a body that states a version, supported
        // or not.
        for version in ["2099-01-01", "v999"] {
            let other = request("tools/list", json!({}), version);
            let (status, _, messages) =
                post(&url, &other, &[good[0], ("Mcp-Method", "tools/list")]).await;
            assert_eq!(status, 400);
            assert_eq!(messages[0]["error"]["code"], -32020, "{version}");
        }

        let initialize = request("initialize", json!({}), "2026-07-28");
        let (status, _, messages) =
            post(&url, &initialize, &[good[0], ("Mcp-Method", "initialize")]).await;
        assert_eq!(status, 404);
        assert_eq!(messages[0]["error"]["code"], -32601);

        let mut malformed = request("tools/list", json!({}), "2026-07-28");
        malformed["params"]["_meta"]["progressToken"] = json!(1.5);
        let (status, _, messages) =
            post(&url, &malformed, &[good[0], ("Mcp-Method", "tools/list")]).await;
        assert_eq!(status, 400);
        assert_eq!(messages[0]["error"]["code"], -32602);
        assert_eq!(messages[0]["id"], 1);

        let unknown = request("vendor/nothing", json!({}), "2026-07-28");
        let (status, _, messages) = post(
            &url,
            &unknown,
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "vendor/nothing"),
            ],
        )
        .await;
        assert_eq!(status, 404);
        assert_eq!(messages[0]["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn notifications_before_the_response_make_an_sse_response() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let call = request(
            "tools/call",
            json!({"name": "log", "_meta": {"io.modelcontextprotocol/logLevel": "info"}}),
            "2026-07-28",
        );
        let (status, content_type, messages) = post(
            &url,
            &call,
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "log"),
            ],
        )
        .await;
        assert_eq!(status, 200);
        assert!(content_type.starts_with("text/event-stream"));
        assert_eq!(messages[0]["method"], "notifications/message");
        assert_eq!(messages[1]["result"]["content"][0]["text"], "logged");
    }

    /// Return a modern call of the tool `name` with extra params.
    fn tool_call(id: i64, name: &str, extra: &Value) -> Value {
        let mut request = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {"elicitation": {}},
                "io.modelcontextprotocol/logLevel": "debug",
                "progressToken": "p"
            }}
        });
        request["params"]
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        request
    }

    /// Post a modern call of the tool `name`, and return its messages.
    async fn post_call(url: &str, id: i64, name: &str, extra: &Value) -> Vec<Value> {
        let headers = [
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", name),
        ];
        let (_, _, messages) = post(url, &tool_call(id, name, extra), &headers).await;
        messages
    }

    #[tokio::test]
    async fn the_messages_of_a_resumed_handler_go_to_the_retry() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let asked = post_call(&url, 1, "greet", &json!({})).await.remove(0);
        let key = asked["result"]["inputRequests"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        let messages = post_call(
            &url,
            2,
            "greet",
            &json!({
                "requestState": asked["result"]["requestState"],
                "inputResponses": {key: {"action": "accept", "content": {"name": "raw"}}}
            }),
        )
        .await;
        let methods: Vec<_> = messages
            .iter()
            .map(|message| message["method"].as_str().unwrap_or("response"))
            .collect();
        assert_eq!(
            methods,
            [
                "notifications/progress",
                "notifications/message",
                "response"
            ]
        );
        assert_eq!(messages[2]["result"]["content"][0]["text"], "Hello, raw");
    }

    #[tokio::test]
    async fn a_panic_answers_the_request() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let messages = timeout(
            Duration::from_secs(5),
            post_call(&url, 1, "panic", &json!({})),
        )
        .await
        .expect("a response");
        assert_eq!(messages[0]["error"]["code"], -32603);
    }

    #[tokio::test]
    async fn a_modern_stream_carries_no_elicitation_completion() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let messages = post_call(&url, 1, "complete", &json!({})).await;
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0]["id"], 1);
    }

    #[tokio::test]
    async fn subscriptions_of_two_clients_are_independent() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let filter = || SubscriptionFilter::default().with_tools_list_changed();
        let (first, second) = (
            connect(&url, SupportedProtocolVersions::default()).await,
            connect(&url, SupportedProtocolVersions::default()).await,
        );
        // Both requests have the same ID, since each client numbers its own.
        let mut one = first.listen(filter()).await.unwrap();
        let mut other = second.listen(filter()).await.unwrap();
        assert_eq!(one.id(), other.id());
        let caller = connect(&url, SupportedProtocolVersions::default()).await;
        caller.call_tool("change", json!({})).await.unwrap();
        for subscription in [&mut one, &mut other] {
            timeout(Duration::from_secs(5), subscription.next())
                .await
                .expect("each subscription receives the change")
                .unwrap();
        }
        drop(one);
        caller.call_tool("change", json!({})).await.unwrap();
        timeout(Duration::from_secs(5), other.next())
            .await
            .expect("the other subscription goes on")
            .unwrap();
    }

    #[tokio::test]
    async fn stopping_the_server_closes_its_subscriptions() {
        let (server, url) = serve(SupportedProtocolVersions::default()).await;
        let client = connect(&url, SupportedProtocolVersions::default()).await;
        let mut subscription = client
            .listen(SubscriptionFilter::default().with_tools_list_changed())
            .await
            .unwrap();
        timeout(Duration::from_secs(5), server.stop())
            .await
            .expect("stop does not wait for the client")
            .unwrap();
        assert!(subscription.next().await.is_none());
    }

    #[tokio::test]
    async fn a_modern_only_server_has_no_sessions() {
        let (_server, url) = serve(SupportedProtocolVersions::modern_only()).await;
        let get = HttpClient::new()
            .get(&url)
            .header("Accept", "text/event-stream")
            .send()
            .await
            .unwrap();
        assert_eq!(get.status().as_u16(), 405);

        let initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                       "clientInfo": {"name": "old", "version": "1"}}
        });
        let (status, _, messages) = post(&url, &initialize, &[]).await;
        assert_eq!(status, 400);
        assert_eq!(messages[0]["error"]["code"], -32022);
        assert_eq!(
            messages[0]["error"]["data"]["supported"],
            json!(["2026-07-28"])
        );

        let client = connect(&url, SupportedProtocolVersions::default()).await;
        assert_eq!(client.era(), Some(Era::Modern));
    }

    #[tokio::test]
    async fn closing_the_stream_cancels_the_request() {
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let (_server, url) =
            serve_with(SupportedProtocolVersions::default(), Some(events_tx)).await;
        let client = connect(&url, SupportedProtocolVersions::default()).await;
        let request = CustomRequest::new("test/wait", ())
            .unwrap()
            .without_timeout();
        let mut send = Box::pin(client.send_request::<Value>(request));
        tokio::select! {
            result = &mut send => panic!("the server answered: {result:?}"),
            started = events.recv() => assert_eq!(started, Some("started")),
        }
        drop(send);
        assert_eq!(events.recv().await, Some("cancelled"));
    }

    /// A server with a tool that mirrors `region` into a header, and a tool
    /// whose annotation breaks the rules.
    struct HeaderServer {
        /// How many times the server listed its tools.
        lists: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ServerHandler for HeaderServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("header-http").with_tools())
        }

        async fn list_tools(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<schema::Cursor>,
        ) -> Result<ListToolsResult> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            let sql = ToolSchema(json!({
                "type": "object",
                "properties": {
                    "region": {"type": "string", "x-mcp-header": "Region"},
                    "query": {"type": "string"}
                }
            }));
            let bad = ToolSchema(json!({
                "type": "object",
                "properties": {"n": {"type": "number", "x-mcp-header": "N"}}
            }));
            Ok(ListToolsResult::new()
                .with_tools(vec![Tool::new("sql", sql), Tool::new("bad", bad)]))
        }

        async fn call_tool(
            &self,
            _ctx: &ServerCtx,
            _name: String,
            arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            let region = arguments
                .and_then(|arguments| arguments.get::<String>("region"))
                .unwrap_or_default();
            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content(region),
            ))
        }
    }

    /// Serve the header test server, and return its URL and list counter.
    async fn serve_headers() -> (ServerHandle, String, Arc<AtomicUsize>) {
        let lists = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&lists);
        let handle = Server::new(move || HeaderServer {
            lists: Arc::clone(&counter),
        })
        .serve_http("127.0.0.1:0")
        .await
        .expect("serve");
        let url = format!("http://{}", handle.bound_addr.as_ref().unwrap());
        (handle, url, lists)
    }

    #[tokio::test]
    async fn the_client_mirrors_annotated_arguments_into_headers() {
        let (_server, url, lists) = serve_headers().await;
        let client = connect(&url, SupportedProtocolVersions::default()).await;
        let call = || client.call_tool("sql", json!({"region": "Hello, 世界", "query": "x"}));

        // The first call knows no schema: the server refuses it, and the
        // client lists the tools and retries with the header.
        let result = call().await.expect("call");
        assert_eq!(result.text(), Some("Hello, 世界"));
        assert_eq!(lists.load(Ordering::SeqCst), 2);

        // The listing leaves out the tool with the invalid annotation.
        let tools = client.list_tools(None).await.expect("list");
        let names: Vec<_> = tools.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["sql"]);

        // A known schema needs no retry.
        let before = lists.load(Ordering::SeqCst);
        assert_eq!(call().await.expect("call").text(), Some("Hello, 世界"));
        assert_eq!(lists.load(Ordering::SeqCst), before);
    }

    #[tokio::test]
    async fn the_server_checks_parameter_headers_against_the_body() {
        let (_server, url, _lists) = serve_headers().await;
        let standard = [
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "sql"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut headers = standard.to_vec();
            headers.extend_from_slice(extra);
            headers
        };
        let call = |arguments: Value| {
            request(
                "tools/call",
                json!({"name": "sql", "arguments": arguments}),
                "2026-07-28",
            )
        };
        let region = call(json!({"region": "us-west1"}));
        for (body, headers, status) in [
            (&region, with(&[("Mcp-Param-Region", "us-west1")]), 200),
            (
                &region,
                with(&[("mcp-param-region", "=?base64?dXMtd2VzdDE=?=")]),
                200,
            ),
            (&region, with(&[]), 400),
            (&region, with(&[("Mcp-Param-Region", "eu-west1")]), 400),
            (
                &region,
                with(&[("Mcp-Param-Region", "=?base64?!!!?=")]),
                400,
            ),
            (
                &call(json!({})),
                with(&[("Mcp-Param-Region", "us-west1")]),
                400,
            ),
            (&call(json!({"region": null})), with(&[]), 200),
            (
                &region,
                with(&[("Mcp-Param-Region", "us-west1"), ("Mcp-Param-Other", "x")]),
                200,
            ),
        ] {
            let (got, _, messages) = post(&url, body, &headers).await;
            assert_eq!(got, status, "{headers:?} {body}");
            if status == 400 {
                assert_eq!(messages[0]["error"]["code"], -32020);
            }
        }
    }

    /// A server that changes the header annotation of its tool without a
    /// notification, on each call of its `rename` tool.
    struct ChangingServer {
        /// Whether the tool has its new annotation.
        renamed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ServerHandler for ChangingServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("changing-http").with_tools())
        }

        async fn list_tools(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<schema::Cursor>,
        ) -> Result<ListToolsResult> {
            let header = if self.renamed.load(Ordering::SeqCst) {
                "Zone"
            } else {
                "Region"
            };
            let sql = ToolSchema(json!({
                "type": "object",
                "properties": {"region": {"type": "string", "x-mcp-header": header}}
            }));
            Ok(ListToolsResult::new().with_tools(vec![Tool::new("sql", sql)]))
        }

        async fn call_tool(
            &self,
            _ctx: &ServerCtx,
            _name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            Ok(CallToolResponse::Result(CallToolResult::new()))
        }
    }

    #[tokio::test]
    async fn the_server_follows_an_annotation_that_changes_silently() {
        let renamed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&renamed);
        let handle = Server::new(move || ChangingServer {
            renamed: Arc::clone(&flag),
        })
        .serve_http("127.0.0.1:0")
        .await
        .expect("serve");
        let url = format!("http://{}", handle.bound_addr.as_ref().unwrap());
        let body = request(
            "tools/call",
            json!({"name": "sql", "arguments": {"region": "eu"}}),
            "2026-07-28",
        );
        let call = async |header: &str| {
            let headers = [
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/call"),
                ("Mcp-Name", "sql"),
                (header, "eu"),
            ];
            post(&url, &body, &headers).await.0
        };
        assert_eq!(call("Mcp-Param-Region").await, 200);
        renamed.store(true, Ordering::SeqCst);
        assert_eq!(call("Mcp-Param-Zone").await, 200);
        assert_eq!(call("Mcp-Param-Region").await, 400);
    }

    /// A server whose `wait` tool runs as a task until it is cancelled.
    struct TaskHttpServer {
        /// The tasks of the server.
        tasks: tmcp::TaskStore,
    }

    #[async_trait]
    impl ServerHandler for TaskHttpServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("task-http")
                .with_tools()
                .with_tasks())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            _name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            let task = self.tasks.spawn(ctx, |task| async move {
                task.cancelled().await;
                Ok(CallToolResult::new())
            })?;
            Ok(CallToolResponse::Task(task))
        }

        async fn get_task(&self, ctx: &ServerCtx, task_id: String) -> Result<schema::Task> {
            self.tasks.get(ctx, &task_id)
        }

        async fn cancel_task(&self, ctx: &ServerCtx, task_id: String) -> Result<()> {
            self.tasks.cancel(ctx, &task_id)
        }
    }

    #[tokio::test]
    async fn task_status_reaches_subscriptions_after_the_call_ends() {
        let tasks = tmcp::TaskStore::new();
        let handle = Server::new(move || TaskHttpServer {
            tasks: tasks.clone(),
        })
        .serve_http("127.0.0.1:0")
        .await
        .expect("serve");
        let url = format!("http://{}", handle.bound_addr.as_ref().unwrap());
        let mut client = Client::new("task-client", "1.0.0")
            .with_capabilities(ClientCapabilities::default().with_tasks());
        client.connect_http(&url).await.expect("connect");

        let CallToolResponse::Task(created) = client
            .call_tool_response("wait", json!({}))
            .await
            .expect("call")
        else {
            panic!("expected a task");
        };
        let id = created.task_id;
        let working = client.get_task(&id).await.expect("get");
        assert_eq!(working.status(), schema::TaskStatus::Working);

        let mut subscription = client
            .listen(SubscriptionFilter::default().with_task(id.clone()))
            .await
            .expect("listen");
        assert_eq!(subscription.accepted().task_ids, Some(vec![id.clone()]));
        client.cancel_task(&id).await.expect("cancel");
        match subscription.next().await {
            Some(ServerNotification::TaskStatus { params }) => {
                assert_eq!(params.task_id, id);
                assert_eq!(params.status(), schema::TaskStatus::Cancelled);
            }
            other => panic!("expected a task status, got {other:?}"),
        }
    }
}
