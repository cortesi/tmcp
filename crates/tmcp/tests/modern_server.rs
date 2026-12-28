//! A dual-era server on a stream transport: modern requests, legacy
//! connections, and the errors that tell them apart.

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Result, Server, ServerCtx, ServerHandler,
        schema::{
            self, ArgumentInfo, CacheHints, CacheScope, CallToolResponse, CallToolResult,
            CompleteContext, CompleteResult, CompletionInfo, ElicitRequestParams, ElicitSchema,
            ListToolsResult, LoggingLevel, Reference, ServerDescription, SupportedProtocolVersions,
            Tool, ToolSchema,
        },
        testutils::WireConnection,
    };

    /// A server with one tool that logs at two levels before it answers.
    struct LoggingServer;

    #[async_trait]
    impl ServerHandler for LoggingServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("modern-server")
                .with_version("1.0.0")
                .with_tools()
                .with_resources()
                .with_logging()
                .with_instructions("Use the echo tool."))
        }

        async fn list_tools(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<schema::Cursor>,
        ) -> Result<ListToolsResult> {
            Ok(ListToolsResult::new().with_tools(vec![Tool::new("echo", ToolSchema::default())]))
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            _name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            ctx.send_log(LoggingLevel::Info, "info line")?;
            ctx.send_log(LoggingLevel::Error, "error line")?;
            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content("echoed"),
            ))
        }
    }

    /// Start a wire connection to a server with `versions`.
    async fn start(versions: SupportedProtocolVersions) -> WireConnection {
        WireConnection::start_server(Server::new(|| LoggingServer).with_protocol_versions(versions))
            .await
            .expect("start server")
    }

    /// Return the modern `_meta` of a request, with extra fields.
    fn meta(extra: &Value) -> Value {
        let mut meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "wire", "version": "1"}
        });
        meta.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        meta
    }

    /// Send a modern request and return its response.
    async fn modern(conn: &mut WireConnection, id: i64, method: &str, params: Value) -> Value {
        let mut params = params;
        params["_meta"] = meta(params.get("_meta").unwrap_or(&json!({})));
        conn.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        conn.recv().await
    }

    #[tokio::test]
    async fn discover_describes_the_server_with_all_its_versions() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        let response = modern(&mut conn, 1, "server/discover", json!({})).await;
        assert_eq!(
            response["result"],
            json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28", "2025-11-25", "2025-06-18"],
                "capabilities": {"tools": {}, "resources": {}, "logging": {}},
                "instructions": "Use the echo tool.",
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "modern-server", "version": "1.0.0"}}
            })
        );
    }

    #[tokio::test]
    async fn modern_results_carry_type_cache_hints_and_server_info() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        let list = modern(&mut conn, 1, "tools/list", json!({})).await;
        assert_eq!(list["result"]["resultType"], "complete");
        assert_eq!(list["result"]["ttlMs"], 0);
        assert_eq!(list["result"]["cacheScope"], "private");
        assert_eq!(
            list["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "modern-server"
        );

        let call = modern(&mut conn, 2, "tools/call", json!({"name": "echo"})).await;
        assert_eq!(call["result"]["resultType"], "complete");
        assert!(call["result"].get("ttlMs").is_none());
    }

    #[tokio::test]
    async fn modern_logging_follows_the_request_level() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        let params =
            json!({"name": "echo", "_meta": {"io.modelcontextprotocol/logLevel": "warning"}});
        let first = modern(&mut conn, 1, "tools/call", params).await;
        assert_eq!(first["method"], "notifications/message", "{first}");
        assert_eq!(first["params"]["level"], "error");
        let response = conn.recv().await;
        assert_eq!(response["id"], 1);

        // Without a level, the request receives no log messages.
        let response = modern(&mut conn, 2, "tools/call", json!({"name": "echo"})).await;
        assert_eq!(response["id"], 2);
        assert_eq!(response["result"]["resultType"], "complete");
    }

    #[tokio::test]
    async fn invalid_modern_requests_get_modern_errors() {
        let mut conn = start(SupportedProtocolVersions::default()).await;

        conn.send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
            "params": {"_meta": {
                "io.modelcontextprotocol/protocolVersion": "2099-01-01",
                "io.modelcontextprotocol/clientCapabilities": {}
            }}
        }))
        .await;
        let response = conn.recv().await;
        assert_eq!(response["error"]["code"], -32022);
        assert_eq!(
            response["error"]["data"],
            json!({
                "supported": ["2026-07-28", "2025-11-25", "2025-06-18"],
                "requested": "2099-01-01"
            })
        );

        conn.send(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/list",
            "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}
        }))
        .await;
        assert_eq!(conn.recv().await["error"]["code"], -32602);

        let ping = modern(&mut conn, 3, "ping", json!({})).await;
        assert_eq!(ping["error"]["code"], -32601);

        let missing = modern(
            &mut conn,
            4,
            "resources/read",
            json!({"uri": "file:///missing"}),
        )
        .await;
        assert_eq!(missing["error"]["code"], -32602);
        assert_eq!(missing["error"]["data"]["uri"], "file:///missing");
    }

    #[tokio::test]
    async fn a_request_without_meta_or_handshake_is_refused() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        for method in ["tools/list", "server/discover"] {
            conn.send(&json!({"jsonrpc": "2.0", "id": 1, "method": method}))
                .await;
            assert_eq!(conn.recv().await["error"]["code"], -32602, "{method}");
        }
    }

    /// Run the legacy handshake on `conn`.
    async fn initialize(conn: &mut WireConnection) -> Value {
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "legacy", "version": "1"}
            }
        }))
        .await;
        let response = conn.recv().await;
        conn.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        response
    }

    #[tokio::test]
    async fn legacy_connections_keep_the_legacy_wire_form() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        let init = initialize(&mut conn).await;
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(init["result"]["serverInfo"]["name"], "modern-server");
        assert!(init["result"].get("resultType").is_none());

        conn.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .await;
        let list = conn.recv().await;
        assert!(list["result"].get("resultType").is_none());
        assert!(list["result"].get("ttlMs").is_none());

        conn.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "server/discover"}))
            .await;
        assert_eq!(conn.recv().await["error"]["code"], -32601);

        conn.send(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "resources/read",
            "params": {"uri": "file:///missing"}
        }))
        .await;
        assert_eq!(conn.recv().await["error"]["code"], -32002);
    }

    #[tokio::test]
    async fn legacy_set_level_filters_log_messages() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        initialize(&mut conn).await;
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "logging/setLevel",
            "params": {"level": "warning"}
        }))
        .await;
        assert_eq!(conn.recv().await["id"], 1);
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "echo"}
        }))
        .await;
        let first = conn.recv().await;
        assert_eq!(first["method"], "notifications/message", "{first}");
        assert_eq!(first["params"]["level"], "error");
        assert_eq!(conn.recv().await["id"], 2);
    }

    #[tokio::test]
    async fn a_modern_only_server_names_its_versions_to_initialize() {
        let mut conn = start(SupportedProtocolVersions::modern_only()).await;
        let response = initialize(&mut conn).await;
        assert_eq!(response["error"]["code"], -32022);
        assert_eq!(
            response["error"]["data"]["supported"],
            json!(["2026-07-28"])
        );
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains("2026-07-28"), "{message}");
    }

    #[tokio::test]
    async fn a_legacy_only_server_acts_as_a_legacy_server() {
        // Like a server of 2025-11-25, it knows no `server/discover` and
        // ignores the modern `_meta`, so a probing client falls back.
        let mut conn = start(SupportedProtocolVersions::legacy_only()).await;
        let response = modern(&mut conn, 1, "server/discover", json!({})).await;
        assert_eq!(response["error"]["code"], -32601);
        let response = modern(&mut conn, 2, "tools/list", json!({})).await;
        assert_eq!(response["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn server_cache_hints_apply_to_cacheable_results() {
        let hints = CacheHints {
            ttl_ms: 60_000,
            scope: CacheScope::Public,
        };
        let mut conn =
            WireConnection::start_server(Server::new(|| LoggingServer).with_cache_hints(hints))
                .await
                .expect("start server");
        for (id, method) in [(1, "tools/list"), (2, "server/discover")] {
            conn.send(&json!({
                "jsonrpc": "2.0", "id": id, "method": method,
                "params": {"_meta": meta(&json!({}))}
            }))
            .await;
            let result = &conn.recv().await["result"];
            assert_eq!(result["ttlMs"], 60_000, "{method}");
            assert_eq!(result["cacheScope"], "public", "{method}");
        }
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"_meta": meta(&json!({})), "name": "echo"}
        }))
        .await;
        let result = &conn.recv().await["result"];
        assert_eq!(result["resultType"], "complete");
        assert!(result.get("ttlMs").is_none());
    }

    #[tokio::test]
    async fn a_malformed_request_is_answered_with_its_id() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        for bad in [
            json!({"progressToken": 1.5}),
            json!({"io.modelcontextprotocol/logLevel": "loud"}),
            json!({"io.modelcontextprotocol/protocolVersion": 20260728}),
        ] {
            let response = modern(&mut conn, 7, "tools/list", json!({"_meta": bad})).await;
            assert_eq!(response["id"], 7, "{response}");
            assert_eq!(response["error"]["code"], -32602, "{response}");
        }
        let response = modern(&mut conn, 8, "tools/list", json!({})).await;
        assert_eq!(response["result"]["resultType"], "complete");
    }

    #[tokio::test]
    async fn a_method_param_does_not_select_the_method() {
        // The server does not advertise prompts, so it knows no `prompts/list`.
        let mut conn = start(SupportedProtocolVersions::default()).await;
        let params = json!({"method": "prompts/list"});
        let response = modern(&mut conn, 1, "tools/list", params).await;
        assert_eq!(response["result"]["tools"][0]["name"], "echo", "{response}");
    }

    #[tokio::test]
    async fn any_unknown_version_string_is_refused_with_the_supported_ones() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        for version in ["v999.0.0", "DRAFT-2027-v1", ""] {
            let params = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": version}});
            let response = modern(&mut conn, 1, "tools/list", params).await;
            assert_eq!(response["error"]["code"], -32022, "{response}");
            assert_eq!(response["error"]["data"]["requested"], version);
        }
    }

    #[tokio::test]
    async fn initialize_is_no_method_of_the_modern_era() {
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::modern_only(),
        ] {
            let mut conn = start(versions).await;
            let params = json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "both", "version": "1"}
            });
            let response = modern(&mut conn, 1, "initialize", params).await;
            assert_eq!(response["error"]["code"], -32601, "{response}");
        }
    }

    /// A server whose completions and custom results are out of the ordinary.
    struct OddServer;

    #[async_trait]
    impl ServerHandler for OddServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("odd-server").with_completions())
        }

        async fn complete(
            &self,
            ctx: &ServerCtx,
            _reference: Reference,
            argument: ArgumentInfo,
            _context: Option<CompleteContext>,
        ) -> Result<CompleteResult> {
            if argument.value == "ask" {
                ctx.elicit(ElicitRequestParams::form("Which?", ElicitSchema::new()))
                    .await?;
            }
            let values = (0..150).map(|n| n.to_string()).collect();
            Ok(CompleteResult {
                completion: CompletionInfo {
                    values,
                    total: None,
                    has_more: None,
                },
                _meta: None,
                _extra: Default::default(),
            })
        }

        async fn custom_request(
            &self,
            _ctx: &ServerCtx,
            method: &str,
            _params: Option<Value>,
        ) -> Result<Value> {
            match method {
                "test/array" => Ok(json!([1, 2])),
                _ => Ok(serde_json::from_str("{")?),
            }
        }
    }

    /// Return the params of a completion request for `value`.
    fn completion(value: &str) -> Value {
        json!({
            "ref": {"type": "ref/prompt", "name": "p"},
            "argument": {"name": "a", "value": value}
        })
    }

    #[tokio::test]
    async fn a_completion_is_cut_to_the_protocol_limit() {
        let mut conn = WireConnection::start(|| OddServer).await.expect("start");
        let response = modern(&mut conn, 1, "completion/complete", completion("x")).await;
        let completion = &response["result"]["completion"];
        assert_eq!(completion["values"].as_array().unwrap().len(), 100);
        assert_eq!(completion["hasMore"], true);
    }

    #[tokio::test]
    async fn a_server_without_completions_does_not_know_the_method() {
        let mut conn = start(SupportedProtocolVersions::default()).await;
        let response = modern(&mut conn, 1, "completion/complete", completion("x")).await;
        assert_eq!(response["error"]["code"], -32601, "{response}");
    }

    #[tokio::test]
    async fn a_completion_cannot_ask_for_input() {
        let mut conn = WireConnection::start(|| OddServer).await.expect("start");
        let mut params = completion("ask");
        params["_meta"] =
            json!({"io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}}});
        let response = modern(&mut conn, 1, "completion/complete", params).await;
        assert_eq!(response["error"]["code"], -32603, "{response}");
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains("elicitation/create"), "{message}");
    }

    #[tokio::test]
    async fn a_handler_fault_is_an_internal_error() {
        let mut conn = WireConnection::start(|| OddServer).await.expect("start");
        for method in ["test/array", "test/json"] {
            let response = modern(&mut conn, 1, method, json!({})).await;
            assert_eq!(response["error"]["code"], -32603, "{response}");
        }
    }
}
