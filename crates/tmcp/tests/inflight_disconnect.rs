//! Regression tests for in-flight requests during client disconnect.

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Result, Server, ServerCtx, ServerHandler,
        schema::{
            CallToolResponse, CallToolResult, ClientCapabilities, Cursor, Implementation,
            InitializeResult, ListToolsResult, ProtocolVersion, ServerCapabilities, TaskMetadata,
            Tool, ToolSchema,
        },
        testutils::make_duplex_pair,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        time::{Duration, sleep, timeout},
    };

    struct SlowToolServer;

    #[async_trait]
    impl ServerHandler for SlowToolServer {
        async fn initialize(
            &self,
            _context: &ServerCtx,
            _protocol_version: ProtocolVersion,
            _capabilities: ClientCapabilities,
            _client_info: Implementation,
        ) -> Result<InitializeResult> {
            Ok(InitializeResult::new("slow-tool-server")
                .with_version("0.1.0")
                .with_capabilities(ServerCapabilities::default().with_tools(None)))
        }

        async fn list_tools(
            &self,
            _context: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListToolsResult> {
            Ok(ListToolsResult::default().with_tool(Tool::new("slow_echo", ToolSchema::default())))
        }

        async fn call_tool(
            &self,
            context: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
            _task: Option<TaskMetadata>,
        ) -> Result<CallToolResponse> {
            match name.as_str() {
                "slow_echo" => sleep(Duration::from_millis(50)).await,
                "until_eof" => {
                    context.connection_closed().await;
                    assert!(!context.is_cancelled());
                }
                _ => panic!("unexpected tool: {name}"),
            }
            Ok(CallToolResponse::result(
                CallToolResult::new().with_text_content("ok"),
            ))
        }
    }

    #[tokio::test]
    async fn request_response_survives_client_write_disconnect() {
        responses_after_eof("slow_echo", 1).await;
    }

    #[tokio::test]
    async fn handler_can_observe_eof_and_still_respond() {
        responses_after_eof("until_eof", 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eof_drains_more_responses_than_the_outbound_queue_can_hold() {
        // Every handler returns at EOF. Some must wait for queue space.
        responses_after_eof("until_eof", 65).await;
    }

    async fn responses_after_eof(tool: &str, count: u64) {
        let server = Server::new(|| SlowToolServer);
        let (server_reader, server_writer, client_reader, mut client_writer) = make_duplex_pair();
        let server_handle = tmcp::ServerHandle::from_stream(server, server_reader, server_writer)
            .await
            .expect("server starts");

        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.1.0" }
            }
        });
        let initialized = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        });
        let mut call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": {}
            }
        });

        client_writer
            .write_all(format!("{initialize}\n{initialized}\n").as_bytes())
            .await
            .expect("initialization written");
        for id in 2..count + 2 {
            call["id"] = json!(id);
            client_writer
                .write_all(format!("{call}\n").as_bytes())
                .await
                .unwrap();
        }
        client_writer.flush().await.expect("requests flushed");
        client_writer.shutdown().await.expect("writer shutdown");
        drop(client_writer);

        let mut reader = BufReader::new(client_reader);
        let mut received = Vec::new();
        let deadline = Duration::from_secs(2);

        timeout(deadline, async {
            loop {
                let mut line = String::new();
                let n = reader
                    .read_line(&mut line)
                    .await
                    .expect("read response line");
                if n == 0 {
                    break;
                }
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_str(line).expect("valid json-rpc");
                if let Some(id) = value["id"].as_u64().filter(|id| *id != 1) {
                    let text = value["result"]["content"][0]["text"]
                        .as_str()
                        .expect("tool text response");
                    assert!(text.contains("\"success\":true") || text == "ok");
                    received.push(id);
                }
            }
        })
        .await
        .expect("response received before timeout");

        received.sort_unstable();
        assert_eq!(received, (2..count + 2).collect::<Vec<_>>());

        timeout(Duration::from_secs(2), server_handle.join())
            .await
            .expect("server task finished")
            .expect("server task succeeded");
    }
}
