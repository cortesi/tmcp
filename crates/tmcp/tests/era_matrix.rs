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
                .with_tools(None)
                .with_resources(None, None)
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
            _task: Option<schema::TaskMetadata>,
        ) -> Result<CallToolResponse> {
            ctx.send_log(
                LoggingLevel::Warning,
                json!({"era": format!("{:?}", ctx.era())}),
            )?;
            Ok(CallToolResponse::result(
                CallToolResult::new().with_text_content(format!("{:?}", ctx.era())),
            ))
        }
    }

    /// The dual-era version set.
    fn dual() -> SupportedProtocolVersions {
        SupportedProtocolVersions::new([ProtocolVersion::V2026_07_28, ProtocolVersion::V2025_11_25])
            .unwrap()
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
        let (description, client, _server, _logs) = connect(dual(), dual()).await;
        let description = description.expect("init");
        assert_eq!(description.era(), Era::Modern);
        assert_eq!(description.protocol_version, ProtocolVersion::V2026_07_28);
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
        let (description, client, _server, _logs) =
            connect(dual(), SupportedProtocolVersions::legacy_only()).await;
        let description = description.expect("init");
        assert_eq!(description.era(), Era::Legacy);
        assert_eq!(description.protocol_version, ProtocolVersion::V2025_11_25);
        let result = client.call_tool("echo", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Legacy"));
        client.ping().await.expect("legacy ping");
    }

    #[tokio::test]
    async fn legacy_client_and_dual_server_speak_legacy() {
        let (description, client, _server, _logs) =
            connect(SupportedProtocolVersions::legacy_only(), dual()).await;
        assert_eq!(description.expect("init").era(), Era::Legacy);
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
        let (description, client, _server, mut logs) = connect(dual(), dual()).await;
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
        let (description, client, _server, _logs) = connect(dual(), dual()).await;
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
        let mut client = Client::new("matrix-client", "1.0.0")
            .with_protocol_versions(dual())
            .with_discovery_timeout(Duration::from_secs(3));
        let description = client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        assert_eq!(description.era(), Era::Legacy);
        assert_eq!(description.server_info.unwrap().name, "silent");
        drop(client);
        server.abort();
    }
}
