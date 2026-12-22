//! Clients and servers of each era combination, over an in-memory stream.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Client, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx,
        ServerHandle, ServerHandler,
        schema::{
            self, CallToolResponse, CallToolResult, Era, ListToolsResult, LoggingLevel,
            ProtocolVersion, ServerDescription, ServerNotification, SupportedProtocolVersions,
            Tool, ToolSchema,
        },
        testutils::make_duplex_pair,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex},
        sync::mpsc,
    };

    /// A server with one tool that logs before it answers.
    struct EchoServer;

    #[async_trait]
    impl ServerHandler for EchoServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("echo-server")
                .with_version("2.0.0")
                .with_tools()
                .with_resources()
                .with_logging())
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
            ctx.send_log(
                LoggingLevel::Warning,
                json!({"era": format!("{:?}", ctx.era())}),
            )?;
            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content(format!("{:?}", ctx.era())),
            ))
        }
    }

    /// A client handler that forwards log notifications to a channel.
    struct Logs(mpsc::UnboundedSender<Value>);

    #[async_trait]
    impl ClientHandler for Logs {
        async fn notification(
            &self,
            _ctx: &ClientCtx,
            notification: ServerNotification,
        ) -> Result<()> {
            if let ServerNotification::LoggingMessage { data, .. } = notification {
                drop(self.0.send(data));
            }
            Ok(())
        }
    }

    /// Connect a client of `client_versions` to an echo server of
    /// `server_versions`, and initialize it.
    async fn connect(
        client_versions: SupportedProtocolVersions,
        server_versions: SupportedProtocolVersions,
    ) -> (
        Result<ServerDescription>,
        Client<Logs>,
        ServerHandle,
        mpsc::UnboundedReceiver<Value>,
    ) {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let server = ServerHandle::from_stream(
            Server::new(|| EchoServer).with_protocol_versions(server_versions),
            server_reader,
            server_writer,
        )
        .await
        .expect("start server");
        let (logs_tx, logs_rx) = mpsc::unbounded_channel();
        let mut client = Client::new("matrix-client", "1.0.0")
            .with_handler(Logs(logs_tx))
            .with_protocol_versions(client_versions);
        let description = client.connect_stream(client_reader, client_writer).await;
        (description, client, server, logs_rx)
    }

    #[tokio::test]
    async fn dual_client_and_dual_server_speak_modern() {
        let (description, client, _server, _logs) = connect(
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::default(),
        )
        .await;
        let description = description.expect("init");
        assert_eq!(
            client.protocol_version(),
            Some(&ProtocolVersion::V2026_07_28)
        );
        assert_eq!(
            client.supported_versions(),
            SupportedProtocolVersions::default().as_slice()
        );
        assert_eq!(description.server_info.unwrap().name, "echo-server");
        assert_eq!(client.era(), Some(Era::Modern));

        let tools = client.list_tools(None).await.expect("list tools");
        assert_eq!(tools.tools.len(), 1);
        assert_eq!(tools.ttl_ms, Some(0));
        let result = client.call_tool("echo", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Modern"));
        client.ping().await.expect("ping as discover");
    }

    #[tokio::test]
    async fn dual_client_falls_back_to_a_legacy_server() {
        let (description, client, _server, _logs) = connect(
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::legacy_only(),
        )
        .await;
        description.expect("init");
        assert_eq!(client.era(), Some(Era::Legacy));
        assert_eq!(client.supported_versions(), [ProtocolVersion::V2025_11_25]);
        let result = client.call_tool("echo", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Legacy"));
        client.ping().await.expect("legacy ping");
    }

    #[tokio::test]
    async fn legacy_client_and_dual_server_speak_legacy() {
        let (description, client, _server, _logs) = connect(
            SupportedProtocolVersions::legacy_only(),
            SupportedProtocolVersions::default(),
        )
        .await;
        description.expect("init");
        assert_eq!(client.era(), Some(Era::Legacy));
        let result = client.call_tool("echo", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Legacy"));
    }

    #[tokio::test]
    async fn modern_client_and_legacy_server_fail_with_an_actionable_error() {
        let (description, client, _server, _logs) = connect(
            SupportedProtocolVersions::modern_only(),
            SupportedProtocolVersions::legacy_only(),
        )
        .await;
        let error = description.expect_err("no shared era");
        assert!(
            error.to_string().contains("legacy"),
            "unexpected error: {error}"
        );
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn modern_set_level_rides_on_each_request() {
        let (description, client, _server, mut logs) = connect(
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::default(),
        )
        .await;
        description.expect("init");

        // Without a level, the modern request receives no log message.
        client.call_tool("echo", json!({})).await.expect("call");
        client
            .set_level(LoggingLevel::Info)
            .await
            .expect("set level");
        client.call_tool("echo", json!({})).await.expect("call");
        let data = logs.recv().await.expect("a log message");
        assert_eq!(data, json!({"era": "Modern"}));
        assert!(logs.try_recv().is_err());
    }

    #[tokio::test]
    async fn modern_errors_decode_into_typed_errors() {
        let (description, client, _server, _logs) = connect(
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::default(),
        )
        .await;
        description.expect("init");
        let error = client
            .read_resource("file:///missing")
            .await
            .expect_err("missing resource");
        assert!(
            matches!(&error, Error::ResourceNotFound { uri } if uri == "file:///missing"),
            "{error:?}"
        );
        let error = client
            .subscribe_resource("file:///a")
            .await
            .expect_err("legacy only");
        assert!(matches!(error, Error::RequiresLegacy(_)), "{error:?}");
    }

    /// A legacy server that never answers `server/discover`, and answers the
    /// handshake.
    async fn silent_legacy_server(reader: DuplexStream, mut writer: DuplexStream) {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"] == "initialize" {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "silent", "version": "1"}
                    }
                });
                let mut line = serde_json::to_vec(&response).unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_probe_falls_back_after_the_discovery_timeout() {
        let (server_reader, client_writer) = duplex(64 * 1024);
        let (client_reader, server_writer) = duplex(64 * 1024);
        let server = tokio::spawn(silent_legacy_server(server_reader, server_writer));
        let mut client =
            Client::new("matrix-client", "1.0.0").with_discovery_timeout(Duration::from_secs(3));
        let description = client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        assert_eq!(client.era(), Some(Era::Legacy));
        assert_eq!(description.server_info.unwrap().name, "silent");
        drop(client);
        server.abort();
    }

    /// Connect a dual-era client to a server that answers each request with
    /// the next of `answers`: a member of the response, and its value. Return
    /// the outcome, and the methods that the server received.
    async fn scripted(answers: Vec<Value>) -> (Result<ServerDescription>, Client, Vec<String>) {
        let (server_reader, mut client_writer) = duplex(64 * 1024);
        let (client_reader, mut writer) = duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let mut methods = Vec::new();
            let mut answers = answers.into_iter();
            let mut lines = BufReader::new(server_reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let message: Value = serde_json::from_str(&line).unwrap();
                methods.push(message["method"].as_str().unwrap().to_owned());
                if message.get("id").is_none() {
                    break;
                }
                let Some(mut response) = answers.next() else {
                    break;
                };
                response["jsonrpc"] = json!("2.0");
                response["id"] = message["id"].clone();
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                if answers.len() == 0 && message["method"] != "initialize" {
                    break;
                }
            }
            (methods, writer)
        });
        let mut client = Client::new("matrix-client", "1.0.0");
        client_writer.flush().await.unwrap();
        let outcome = client.connect_stream(client_reader, client_writer).await;
        let (methods, _writer) = server.await.unwrap();
        (outcome, client, methods)
    }

    /// Return the answer that refuses a version, with `data`.
    fn refusal(data: &Value) -> Value {
        json!({"error": {"code": -32022, "message": "unsupported version", "data": data}})
    }

    /// Return the answer to `server/discover` with the versions `supported`.
    fn discovery(supported: &[&str]) -> Value {
        json!({"result": {
            "resultType": "complete",
            "supportedVersions": supported,
            "capabilities": {},
            "ttlMs": 0,
            "cacheScope": "private"
        }})
    }

    #[tokio::test]
    async fn a_refused_probe_is_retried_once_with_a_shared_version() {
        let refused = refusal(&json!({"supported": ["2026-07-28"], "requested": "2026-07-28"}));
        let (outcome, client, methods) =
            scripted(vec![refused.clone(), discovery(&["2026-07-28"])]).await;
        outcome.expect("the retry succeeds");
        assert_eq!(client.era(), Some(Era::Modern));
        assert_eq!(methods, ["server/discover", "server/discover"]);

        let (outcome, client, methods) = scripted(vec![refused.clone(), refused]).await;
        let error = outcome.expect_err("a second refusal");
        assert!(matches!(error, Error::Protocol(_)), "{error:?}");
        assert!(!client.is_connected());
        assert_eq!(methods, ["server/discover", "server/discover"]);
    }

    #[tokio::test]
    async fn a_refusal_without_a_shared_version_ends_the_connection() {
        let foreign = refusal(&json!({"supported": ["2027-01-01"], "requested": "2026-07-28"}));
        let (outcome, _client, methods) = scripted(vec![foreign]).await;
        let message = outcome.expect_err("no shared version").to_string();
        assert!(message.contains("2027-01-01"), "{message}");
        assert!(message.contains("2026-07-28"), "{message}");
        assert_eq!(methods, ["server/discover"]);

        // A refusal comes from a modern server, even when its data is broken.
        let (outcome, _client, methods) = scripted(vec![refusal(&json!("?"))]).await;
        outcome.expect_err("no shared version");
        assert_eq!(methods, ["server/discover"]);
    }

    #[tokio::test]
    async fn a_refusal_with_a_shared_legacy_version_leads_to_the_handshake() {
        let legacy = refusal(&json!({"supported": ["2025-06-18"], "requested": "2026-07-28"}));
        let selects = |version: &str| {
            json!({"result": {
                "protocolVersion": version,
                "capabilities": {},
                "serverInfo": {"name": "scripted", "version": "1"}
            }})
        };
        let (outcome, client, methods) =
            scripted(vec![legacy.clone(), selects("2025-06-18")]).await;
        outcome.expect("the handshake succeeds");
        assert_eq!(client.era(), Some(Era::Legacy));
        assert_eq!(
            methods,
            ["server/discover", "initialize", "notifications/initialized"]
        );

        // The handshake cannot select a modern version.
        let (outcome, _client, _methods) = scripted(vec![legacy, selects("2026-07-28")]).await;
        let error = outcome.expect_err("a modern selection");
        assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    }

    #[tokio::test]
    async fn an_unknown_version_in_the_list_does_not_hide_the_shared_one() {
        let (outcome, client, _methods) = scripted(vec![discovery(&["next", "2026-07-28"])]).await;
        outcome.expect("init");
        assert_eq!(client.era(), Some(Era::Modern));
        assert_eq!(client.supported_versions().len(), 2);
    }
}
