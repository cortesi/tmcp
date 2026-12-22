//! Interoperability with rmcp, the official Rust SDK, in both protocol eras
//! and both directions.

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, result::Result as StdResult, sync::Arc};

    use async_trait::async_trait;
    use rmcp::{
        ClientLifecycleMode, ClientServiceExt, RoleClient, RoleServer, Service, ServiceExt,
        handler::server,
        model as rmcp_model,
        service::{RequestContext, RunningService},
    };
    use rmcp_model::{CallToolRequestParams, InitializeRequestParams, PaginatedRequestParams};
    use serde_json::json;
    use tmcp::{
        Arguments, Client, Error, Result, Server, ServerCtx, ServerHandle, ServerHandler,
        TOOL_ERROR_INVALID_INPUT, schema::*,
    };
    use tokio::{
        io::{DuplexStream, duplex},
        task::JoinHandle,
    };

    struct EchoConnection;

    #[async_trait]
    impl ServerHandler for EchoConnection {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("test-server")
                .with_version("0.1.0")
                .with_tools(Some(true)))
        }

        async fn list_tools(
            &self,
            _context: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListToolsResult> {
            tracing::info!("EchoConnection.tools_list called");
            let schema = ToolSchema::default()
                .with_property(
                    "message",
                    json!({
                        "type": "string",
                        "description": "The message to echo"
                    }),
                )
                .with_required("message");

            Ok(ListToolsResult::new()
                .with_tool(Tool::new("echo", schema).with_description("Echoes the input message")))
        }

        async fn call_tool(
            &self,
            _context: &ServerCtx,
            name: String,
            arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            if name != "echo" {
                return Err(Error::ToolNotFound(name));
            }

            let Some(args) = arguments else {
                return Ok(CallToolResult::error(
                    TOOL_ERROR_INVALID_INPUT,
                    "echo: Missing arguments",
                )
                .into());
            };
            let Some(message) = args.get::<String>("message") else {
                return Ok(CallToolResult::error(
                    TOOL_ERROR_INVALID_INPUT,
                    "echo: Missing message parameter",
                )
                .into());
            };

            Ok(CallToolResponse::result(CallToolResult {
                content: vec![ContentBlock::Text(TextContent {
                    text: message,
                    annotations: None,
                    _meta: None,
                })],
                is_error: Some(false),
                structured_content: None,
                _meta: None,
                _extra: Default::default(),
            }))
        }
    }

    /// Start a tmcp echo server of `versions` on one end of a duplex pair,
    /// and return the handle and the other end.
    async fn tmcp_server(
        versions: SupportedProtocolVersions,
    ) -> (ServerHandle, (DuplexStream, DuplexStream)) {
        let (client_reader, server_writer) = duplex(8192);
        let (server_reader, client_writer) = duplex(8192);
        let server = Server::new(|| EchoConnection).with_protocol_versions(versions);
        let handle = ServerHandle::from_stream(server, server_reader, server_writer)
            .await
            .expect("start server");
        (handle, (client_reader, client_writer))
    }

    /// Call the echo tool through an rmcp client, and check its answer.
    async fn echo_through<S>(client: &RunningService<RoleClient, S>)
    where
        S: Service<RoleClient>,
    {
        let tools = client.list_tools(None).await.expect("list tools");
        assert_eq!(tools.tools.len(), 1);
        assert_eq!(tools.tools[0].name, "echo");
        let mut args = serde_json::Map::new();
        args.insert("message".to_string(), json!("Hello from rmcp!"));
        let result = client
            .call_tool(CallToolRequestParams::new("echo").with_arguments(args))
            .await
            .expect("call echo");
        match &result.content[0] {
            rmcp_model::ContentBlock::Text(text) => assert_eq!(text.text, "Hello from rmcp!"),
            other => panic!("expected text content, got {other:?}"),
        }
    }

    /// Return the protocol version that an rmcp client settled on.
    fn version_of<S>(client: &RunningService<RoleClient, S>) -> Option<rmcp_model::ProtocolVersion>
    where
        S: Service<RoleClient>,
    {
        client.peer_info().map(|info| info.protocol_version.clone())
    }

    /// The dual-era version set.
    fn dual() -> SupportedProtocolVersions {
        SupportedProtocolVersions::new([ProtocolVersion::V2026_07_28, ProtocolVersion::V2025_11_25])
            .unwrap()
    }

    #[tokio::test]
    async fn an_rmcp_client_speaks_legacy_to_a_tmcp_server() {
        let (_server, transport) = tmcp_server(SupportedProtocolVersions::default()).await;
        let client = ().serve(transport).await.expect("connect");
        assert_ne!(
            version_of(&client),
            Some(rmcp_model::ProtocolVersion::V_2026_07_28)
        );
        echo_through(&client).await;
    }

    #[tokio::test]
    async fn an_rmcp_client_speaks_modern_to_a_tmcp_server() {
        let (_server, transport) = tmcp_server(dual()).await;
        let client = ()
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![rmcp_model::ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .expect("connect");
        assert_eq!(
            version_of(&client),
            Some(rmcp_model::ProtocolVersion::V_2026_07_28)
        );
        echo_through(&client).await;
    }

    #[tokio::test]
    async fn an_auto_rmcp_client_falls_back_to_a_legacy_tmcp_server() {
        let (_server, transport) = tmcp_server(SupportedProtocolVersions::legacy_only()).await;
        let client = ()
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Auto {
                    preferred_versions: vec![rmcp_model::ProtocolVersion::V_2026_07_28],
                    legacy_version: None,
                },
            )
            .await
            .expect("connect");
        assert_ne!(
            version_of(&client),
            Some(rmcp_model::ProtocolVersion::V_2026_07_28)
        );
        echo_through(&client).await;
    }

    /// An rmcp server with one tool that reverses a string.
    #[derive(Debug, Clone)]
    struct ReverseServer;

    impl server::ServerHandler for ReverseServer {
        async fn initialize(
            &self,
            _request: InitializeRequestParams,
            _ctx: RequestContext<RoleServer>,
        ) -> StdResult<rmcp_model::InitializeResult, rmcp::ErrorData> {
            Ok(rmcp_model::InitializeResult::new(
                rmcp_model::ServerCapabilities::builder()
                    .enable_tools()
                    .build(),
            )
            .with_server_info(rmcp_model::Implementation::new("test-rmcp-server", "0.1.0")))
        }

        fn get_info(&self) -> rmcp_model::ServerConfig {
            rmcp_model::ServerConfig::new(
                rmcp_model::ServerCapabilities::builder()
                    .enable_tools()
                    .build(),
            )
            .with_server_info(rmcp_model::Implementation::new("test-rmcp-server", "0.1.0"))
        }

        async fn list_tools(
            &self,
            _params: Option<PaginatedRequestParams>,
            _ctx: RequestContext<RoleServer>,
        ) -> StdResult<rmcp_model::ListToolsResult, rmcp::ErrorData> {
            let schema = json!({
                "type": "object",
                "properties": {"text": {"type": "string", "description": "Text to reverse"}},
                "required": ["text"]
            });
            let serde_json::Value::Object(schema) = schema else {
                unreachable!("the schema is an object");
            };
            Ok(rmcp_model::ListToolsResult::with_all_items(vec![
                rmcp_model::Tool::new("reverse", "Reverses a string", Arc::new(schema)),
            ]))
        }

        async fn call_tool(
            &self,
            params: CallToolRequestParams,
            _ctx: RequestContext<RoleServer>,
        ) -> StdResult<rmcp_model::CallToolResponse, rmcp::ErrorData> {
            if params.name != "reverse" {
                return Err(rmcp::ErrorData::invalid_request("Unknown tool", None));
            }
            let text = params
                .arguments
                .as_ref()
                .and_then(|args| args.get("text"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| rmcp::ErrorData::invalid_params("reverse: Missing text", None))?;
            let reversed = text.chars().rev().collect::<String>();
            Ok(
                rmcp_model::CallToolResult::success(vec![rmcp_model::ContentBlock::text(reversed)])
                    .into(),
            )
        }
    }

    /// Serve the rmcp reverse server on one end of a duplex pair, and
    /// connect a tmcp client of `versions` to the other.
    async fn connect_to_rmcp(versions: SupportedProtocolVersions) -> (Client, JoinHandle<()>) {
        let (client_reader, server_writer) = duplex(8192);
        let (server_reader, client_writer) = duplex(8192);
        let server = tokio::spawn(async move {
            let service = ReverseServer
                .serve((server_reader, server_writer))
                .await
                .expect("serve");
            service.waiting().await.ok();
        });
        let mut client = Client::new("test-client", "0.1.0").with_protocol_versions(versions);
        let description = client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("connect");
        assert_eq!(
            description
                .server_info
                .as_ref()
                .map(|info| info.name.as_str()),
            Some("test-rmcp-server")
        );
        (client, server)
    }

    #[tokio::test]
    async fn a_tmcp_client_reaches_an_rmcp_server_in_each_era() {
        for (versions, era) in [
            (dual(), Era::Modern),
            (SupportedProtocolVersions::legacy_only(), Era::Legacy),
        ] {
            let (client, server) = connect_to_rmcp(versions).await;
            assert_eq!(client.era(), Some(era));
            let tools = client.list_tools(None).await.expect("list tools");
            assert_eq!(tools.tools.len(), 1);
            assert_eq!(tools.tools[0].name, "reverse");
            let mut args = HashMap::new();
            args.insert("text".to_string(), json!("hello"));
            let result = client.call_tool("reverse", args).await.expect("call");
            assert_eq!(result.text(), Some("olleh"), "{era:?}");
            server.abort();
        }
    }
}
