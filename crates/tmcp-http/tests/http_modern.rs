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
    use futures::future::join_all;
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
    use tokio::{
        join, select,
        sync::mpsc,
        time::{sleep, timeout},
    };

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
            // A client that sets a log level gets a stream.
            ctx.send_log(LoggingLevel::Error, "waiting")?;
            events.send("started").ok();
            select! {
                () = ctx.cancelled() => {}
                () = ctx.connection_closed() => {}
            }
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
        let handle = Server::new(move || HttpServer {
            events: events.clone(),
        })
        .with_protocol_versions(versions)
        .serve_http("127.0.0.1:0")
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
        } else {
            serde_json::from_str(&text).into_iter().collect()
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

    /// The headers of a request body, as a client mirrors them.
    fn mirrored(body: &Value) -> Vec<(&str, &str)> {
        let mut headers = Vec::new();
        if let Some(version) =
            body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str()
        {
            headers.push(("MCP-Protocol-Version", version));
        }
        headers.push(("Mcp-Method", body["method"].as_str().unwrap()));
        if let Some(name) = body["params"]["name"].as_str() {
            headers.push(("Mcp-Name", name));
        }
        headers
    }

    /// Return `headers` with the value of `name` replaced, or removed.
    fn with_header<'a>(
        mut headers: Vec<(&'a str, &'a str)>,
        name: &'a str,
        value: Option<&'a str>,
    ) -> Vec<(&'a str, &'a str)> {
        headers.retain(|(header, _)| *header != name);
        headers.extend(value.map(|value| (name, value)));
        headers
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_have_the_specified_status() {
        const VERSION: &str = "MCP-Protocol-Version";
        let call = request("tools/call", json!({"name": "echo"}), "2026-07-28");
        let list = request("tools/list", json!({}), "2026-07-28");
        let mut no_capabilities = list.clone();
        no_capabilities["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .remove("io.modelcontextprotocol/clientCapabilities");
        let mut no_version = list.clone();
        no_version["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .remove("io.modelcontextprotocol/protocolVersion");
        let mut no_meta = list.clone();
        no_meta["params"] = json!({});
        let mut number_version = list.clone();
        number_version["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(7);
        let mut bad_token = list.clone();
        bad_token["params"]["_meta"]["progressToken"] = json!(1.5);
        let greet = request("tools/call", json!({"name": "greet"}), "2026-07-28");
        let modern = |body| with_header(mirrored(body), VERSION, Some("2026-07-28"));
        let named = |value| with_header(mirrored(&call), "Mcp-Name", value);
        let twice = |name, value| {
            let mut headers = mirrored(&call);
            headers.push((name, value));
            headers
        };

        let mut rows = vec![
            ("a good call", mirrored(&call), &call, 200, None),
            (
                "a Base64 name",
                named(Some("=?base64?ZWNobw==?=")),
                &call,
                200,
                None,
            ),
            ("a padded name", named(Some("  echo  ")), &call, 200, None),
            (
                "a session ID",
                twice("Mcp-Session-Id", "stale"),
                &call,
                200,
                None,
            ),
            (
                "no version header",
                with_header(mirrored(&call), VERSION, None),
                &call,
                400,
                Some(-32020),
            ),
            (
                "another version header",
                with_header(mirrored(&call), VERSION, Some("2025-11-25")),
                &call,
                400,
                Some(-32020),
            ),
            (
                "no method header",
                with_header(mirrored(&call), "Mcp-Method", None),
                &call,
                400,
                Some(-32020),
            ),
            (
                "another method header",
                with_header(mirrored(&call), "Mcp-Method", Some("tools/list")),
                &call,
                400,
                Some(-32020),
            ),
            (
                "another case of the method",
                with_header(mirrored(&call), "Mcp-Method", Some("TOOLS/CALL")),
                &call,
                400,
                Some(-32020),
            ),
            ("no name header", named(None), &call, 400, Some(-32020)),
            (
                "another name header",
                named(Some("other")),
                &call,
                400,
                Some(-32020),
            ),
            (
                "a bad Base64 name",
                named(Some("=?base64?ZWNobw?=")),
                &call,
                400,
                Some(-32020),
            ),
            (
                "a second name header",
                twice("Mcp-Name", "other"),
                &call,
                400,
                Some(-32020),
            ),
            (
                "a second method header",
                twice("Mcp-Method", "tools/list"),
                &call,
                400,
                Some(-32020),
            ),
            (
                "a second version header",
                twice(VERSION, "2025-11-25"),
                &call,
                400,
                Some(-32020),
            ),
            ("no _meta", modern(&no_meta), &no_meta, 400, Some(-32602)),
            (
                "no version in _meta",
                modern(&no_version),
                &no_version,
                400,
                Some(-32602),
            ),
            (
                "no version in _meta or header",
                mirrored(&no_version),
                &no_version,
                400,
                Some(-32602),
            ),
            (
                "a session ID and no _meta",
                with_header(modern(&no_meta), "Mcp-Session-Id", Some("stale")),
                &no_meta,
                400,
                Some(-32602),
            ),
            (
                "an unknown version header and no _meta",
                with_header(mirrored(&no_meta), VERSION, Some("DRAFT-2026")),
                &no_meta,
                400,
                Some(-32602),
            ),
            (
                "a number as the version",
                modern(&number_version),
                &number_version,
                400,
                Some(-32602),
            ),
            (
                "no client capabilities",
                mirrored(&no_capabilities),
                &no_capabilities,
                400,
                Some(-32602),
            ),
            (
                "a fraction as the progress token",
                mirrored(&bad_token),
                &bad_token,
                400,
                Some(-32602),
            ),
            (
                "a capability the client lacks",
                mirrored(&greet),
                &greet,
                400,
                Some(-32021),
            ),
        ];
        let unsupported: Vec<_> = ["2099-01-01", "v999.0.0", "DRAFT-2026", "2025-11-25"]
            .map(|version| request("tools/list", json!({}), version))
            .into();
        for body in &unsupported {
            rows.push((
                "an unsupported version",
                mirrored(body),
                body,
                400,
                Some(-32022),
            ));
            rows.push((
                "a supported header over an unsupported version",
                modern(body),
                body,
                400,
                Some(-32020),
            ));
        }
        let unknown: Vec<_> = [
            "vendor/nothing",
            "initialize",
            "ping",
            "logging/setLevel",
            "resources/subscribe",
            "resources/unsubscribe",
        ]
        .map(|method| request(method, json!({}), "2026-07-28"))
        .into();
        for body in &unknown {
            rows.push((
                "a method outside the revision",
                mirrored(body),
                body,
                404,
                Some(-32601),
            ));
        }

        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::modern_only(),
        ] {
            let supported: Vec<_> = versions.as_slice().iter().map(|v| v.as_str()).collect();
            let (_server, url) = serve(versions.clone()).await;
            for (name, headers, body, status, code) in &rows {
                let (got, content_type, messages) = post(&url, body, headers).await;
                let row = format!("{name}: {headers:?} {body} -> {messages:?}");
                assert_eq!(got, *status, "{row}");
                assert!(content_type.starts_with("application/json"), "{row}");
                assert_eq!(messages[0]["id"], 1, "{row}");
                let error = &messages[0]["error"];
                assert_eq!(error["code"].as_i64(), *code, "{row}");
                if *code == Some(-32022) {
                    let requested =
                        &body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"];
                    assert_eq!(error["data"]["requested"], *requested, "{row}");
                    assert_eq!(error["data"]["supported"], json!(supported), "{row}");
                }
            }
        }
    }

    #[tokio::test]
    async fn only_a_request_is_a_modern_message() {
        let notification = json!({"jsonrpc": "2.0", "method": "vendor/hello"});
        let response = json!({"jsonrpc": "2.0", "id": 1, "result": {}});
        let batch = json!([request("tools/list", json!({}), "2026-07-28")]);
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::modern_only(),
        ] {
            let (_server, url) = serve(versions).await;
            for body in [&notification, &response, &batch] {
                let (status, _, messages) =
                    post(&url, body, &[("MCP-Protocol-Version", "2026-07-28")]).await;
                assert_eq!(status, 400, "{body}");
                assert_eq!(messages[0]["error"]["code"], -32600, "{body}");
                assert_eq!(messages[0].get("id"), None, "{body}");
            }
        }
    }

    #[tokio::test]
    async fn a_session_does_not_exempt_a_modern_request() {
        let (_server, url) = serve(SupportedProtocolVersions::default()).await;
        let initialized = HttpClient::new()
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                           "clientInfo": {"name": "old", "version": "1"}}
            }))
            .send()
            .await
            .unwrap();
        let session = initialized.headers()["Mcp-Session-Id"].to_str().unwrap();
        let call = request("tools/call", json!({"name": "era"}), "2026-07-28");
        let mut headers = mirrored(&call);
        headers.push(("Mcp-Session-Id", session));
        let (status, _, messages) = post(&url, &call, &headers).await;
        assert_eq!(status, 200);
        assert_eq!(messages[0]["result"]["content"][0]["text"], "Modern");

        let headers = with_header(headers, "Mcp-Name", Some("other"));
        let (status, _, messages) = post(&url, &call, &headers).await;
        assert_eq!(status, 400);
        assert_eq!(messages[0]["error"]["code"], -32020);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_status_does_not_depend_on_timing() {
        let (_server, url, _lists) = serve_headers(Duration::from_millis(50)).await;
        let unknown = request("vendor/slow", json!({}), "2026-07-28");
        let capability = request("tools/call", json!({"name": "ask"}), "2026-07-28");
        let mismatch = request(
            "tools/call",
            json!({"name": "sql", "arguments": {"region": "us-west1"}}),
            "2026-07-28",
        );
        let posts = (0..50).flat_map(|_| {
            [
                (&unknown, 404, -32601),
                (&capability, 400, -32021),
                (&mismatch, 400, -32020),
            ]
        });
        join_all(posts.map(async |(body, status, code)| {
            let (got, _, messages) = post(&url, body, &mirrored(body)).await;
            assert_eq!(got, status, "{messages:?}");
            assert_eq!(messages[0]["error"]["code"], code);
        }))
        .await;
    }

    #[tokio::test]
    async fn a_loopback_server_refuses_a_rebound_host() {
        let (server, url) = serve(SupportedProtocolVersions::default()).await;
        let port = server
            .bound_addr
            .as_ref()
            .unwrap()
            .rsplit_once(':')
            .unwrap()
            .1
            .to_owned();
        let discover = request("server/discover", json!({}), "2026-07-28");
        for (name, status) in [
            ("evil.example.com", 403),
            ("127.0.0.1.evil.example.com", 403),
            ("192.0.2.1", 403),
            ("127.0.0.1", 200),
            ("LocalHost", 200),
            ("[::1]", 200),
        ] {
            for host in [name.to_owned(), format!("{name}:{port}")] {
                let origin = format!("http://{host}");
                let mut headers = mirrored(&discover);
                headers.push(("Host", &host));
                let (got, _, _) = post(&url, &discover, &headers).await;
                assert_eq!(got, status, "{host}");
                headers.push(("Origin", &origin));
                let (got, _, _) = post(&url, &discover, &headers).await;
                assert_eq!(got, status, "{host} with an Origin");
            }
        }
        let mut headers = mirrored(&discover);
        headers.push(("Origin", "http://evil.example.com"));
        assert_eq!(post(&url, &discover, &headers).await.0, 403);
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
        let delete = HttpClient::new().delete(&url).send().await.unwrap();
        assert_eq!(delete.status().as_u16(), 405);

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
    async fn closing_the_post_cancels_the_request() {
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let (_server, url) =
            serve_with(SupportedProtocolVersions::default(), Some(events_tx)).await;
        let client = connect(&url, SupportedProtocolVersions::default()).await;
        let custom = CustomRequest::new("test/wait", ())
            .unwrap()
            .without_timeout();
        let mut send = Box::pin(client.send_request::<Value>(custom));
        select! {
            result = &mut send => panic!("the server answered: {result:?}"),
            started = events.recv() => assert_eq!(started, Some("started")),
        }
        drop(send);
        let ended = timeout(Duration::from_secs(5), events.recv()).await;
        assert_eq!(ended, Ok(Some("cancelled")));

        // The same holds once the response is a stream.
        let log_level = json!({"_meta": {"io.modelcontextprotocol/logLevel": "info"}});
        let wait = request("test/wait", log_level, "2026-07-28");
        let mut stream = open(&url, &wait).await;
        let logged = read_messages(&mut stream, 1).await;
        assert_eq!(logged[0]["method"], "notifications/message");
        assert_eq!(events.recv().await, Some("started"));
        drop(stream);
        let ended = timeout(Duration::from_secs(5), events.recv()).await;
        assert_eq!(ended, Ok(Some("cancelled")));
    }

    /// Read from a response body until it has `count` messages, or ends.
    async fn read_messages(response: &mut reqwest::Response, count: usize) -> Vec<Value> {
        let mut text = String::new();
        loop {
            let messages: Vec<Value> = text
                .split_inclusive("\n\n")
                .filter(|event| event.ends_with("\n\n"))
                .filter_map(|event| event.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect();
            if messages.len() >= count {
                return messages;
            }
            match response.chunk().await.expect("a clean body") {
                Some(chunk) => text.push_str(str::from_utf8(&chunk).unwrap()),
                None => return messages,
            }
        }
    }

    /// Send a modern request, and return its response before its body.
    async fn open(url: &str, body: &Value) -> reqwest::Response {
        let mut request = HttpClient::new().post(url).json(body);
        for (name, value) in mirrored(body) {
            request = request.header(name, value);
        }
        request.send().await.expect("post")
    }

    #[tokio::test]
    async fn stopping_the_server_ends_a_subscription_with_its_result() {
        let (server, url) = serve(SupportedProtocolVersions::default()).await;
        let listen = request(
            "subscriptions/listen",
            json!({"notifications": {"toolsListChanged": true}}),
            "2026-07-28",
        );
        let mut stream = open(&url, &listen).await;
        let acknowledged = read_messages(&mut stream, 1).await;
        assert_eq!(
            acknowledged[0]["method"],
            "notifications/subscriptions/acknowledged"
        );

        let (stopped, rest) = timeout(Duration::from_secs(5), async {
            join!(server.stop(), read_messages(&mut stream, usize::MAX))
        })
        .await
        .expect("the server stops while a subscription is open");
        stopped.unwrap();
        assert_eq!(rest.len(), 1, "{rest:?}");
        assert_eq!(rest[0]["id"], 1);
        assert_eq!(rest[0]["result"]["resultType"], "complete");
        assert_eq!(
            rest[0]["result"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            1
        );
    }

    #[tokio::test]
    async fn stopping_the_server_cancels_the_running_requests() {
        for versions in [
            SupportedProtocolVersions::modern_only(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let (events_tx, mut events) = mpsc::unbounded_channel();
            let (server, url) = serve_with(versions.clone(), Some(events_tx)).await;
            let client = connect(&url, versions).await;
            let request = CustomRequest::new("test/wait", ())
                .unwrap()
                .without_timeout();
            let stop = async {
                assert_eq!(events.recv().await, Some("started"));
                server.stop().await.unwrap();
                assert_eq!(events.recv().await, Some("cancelled"));
            };
            let (result, ()) = timeout(Duration::from_secs(5), async {
                join!(client.send_request::<Value>(request), stop)
            })
            .await
            .expect("the server stops while a request runs");
            // A handler that ends within the grace period still answers.
            result.unwrap();
        }
    }

    /// A server with a tool that mirrors `region` into a header, and a tool
    /// whose annotation breaks the rules.
    struct HeaderServer {
        /// How many times the server listed its tools.
        lists: Arc<AtomicUsize>,
        /// How long the server takes before it refuses anything.
        delay: Duration,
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
            sleep(self.delay).await;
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

        async fn custom_request(
            &self,
            _ctx: &ServerCtx,
            method: &str,
            _params: Option<Value>,
        ) -> Result<Value> {
            sleep(self.delay).await;
            Err(tmcp::Error::MethodNotFound(method.to_owned()))
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            if name == "ask" {
                sleep(self.delay).await;
                ctx.elicit(ElicitRequestParams::form("name?", ElicitSchema::new()))
                    .await?;
            }
            let region = arguments
                .and_then(|arguments| arguments.get::<String>("region"))
                .unwrap_or_default();
            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content(region),
            ))
        }
    }

    /// Serve the header test server, and return its URL and list counter.
    async fn serve_headers(delay: Duration) -> (ServerHandle, String, Arc<AtomicUsize>) {
        let lists = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&lists);
        let handle = Server::new(move || HeaderServer {
            lists: Arc::clone(&counter),
            delay,
        })
        .serve_http("127.0.0.1:0")
        .await
        .expect("serve");
        let url = format!("http://{}", handle.bound_addr.as_ref().unwrap());
        (handle, url, lists)
    }

    #[tokio::test]
    async fn the_client_mirrors_annotated_arguments_into_headers() {
        let (_server, url, lists) = serve_headers(Duration::ZERO).await;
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
        let (_server, url, _lists) = serve_headers(Duration::ZERO).await;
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
                with(&[
                    ("Mcp-Param-Region", "eu-west1"),
                    ("Mcp-Param-Region", "us-west1"),
                ]),
                400,
            ),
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
