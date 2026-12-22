//! Macro derive tests for the tmcp procedural macros.

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        marker::PhantomData,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    use tmcp::{
        Error, Result, ServerCtx, ServerHandler, ToolGroup, ToolResponse, ToolResult, ToolSet,
        delegate_server_handler, mcp_server,
        schema::*,
        testutils::{TestServerContext, connected_client_and_server},
        tool, tool_group,
    };

    #[derive(Debug, Serialize, Deserialize, JsonSchema)]
    struct EchoParams {
        message: String,
    }

    #[derive(Debug, Serialize, Deserialize, JsonSchema)]
    struct AddParams {
        a: f64,
        b: f64,
    }

    #[derive(Debug, Serialize, ToolResponse, JsonSchema)]
    struct PingResponse {
        message: String,
    }

    #[derive(Debug, Default)]
    struct TestServer;

    struct DelegatedState(String);

    #[tool(read_only)]
    /// Return a message through delegated state.
    async fn delegated_echo(
        state: &DelegatedState,
        _ctx: &ServerCtx,
        params: EchoParams,
    ) -> ToolResult<PingResponse> {
        Ok(PingResponse {
            message: format!("{}{}", state.0, params.message),
        })
    }

    #[tool]
    /// Return an upper-case message through delegated state.
    async fn delegated_upper(
        state: &DelegatedState,
        params: EchoParams,
    ) -> ToolResult<PingResponse> {
        Ok(PingResponse {
            message: format!("{}{}", state.0, params.message.to_uppercase()),
        })
    }

    #[tool_group(
        state = DelegatedState,
        tools = [delegated_echo, delegated_upper]
    )]
    struct DelegatedTools;

    #[tool_group(state = DelegatedState, tools = [delegated_echo])]
    struct DuplicateDelegatedTools;

    #[derive(Debug)]
    struct GroupDelegatingServer {
        prefix: String,
    }

    #[mcp_server(
        tool_groups = [DelegatedTools],
        tool_state_fn = delegated_state,
        tool_state_param = (tenant_id: String, "Tenant identifier.")
    )]
    impl GroupDelegatingServer {
        async fn delegated_state(
            &self,
            arguments: Option<&tmcp::Arguments>,
        ) -> ToolResult<DelegatedState> {
            if arguments
                .and_then(|args| args.get::<String>("tenant_id"))
                .as_deref()
                != Some("acme")
            {
                return Err(tmcp::ToolError::new("invalid tenant id"));
            }
            Ok(DelegatedState(self.prefix.clone()))
        }
    }

    #[derive(Debug)]
    struct DuplicateGroupServer;

    #[mcp_server(
        tool_groups = [DelegatedTools, DuplicateDelegatedTools],
        tool_state_fn = delegated_state
    )]
    impl DuplicateGroupServer {
        async fn delegated_state(
            &self,
            _arguments: Option<&tmcp::Arguments>,
        ) -> ToolResult<DelegatedState> {
            Ok(DelegatedState(String::new()))
        }
    }

    #[derive(Default)]
    struct ToolsetGroupServer {
        tools: ToolSet,
    }

    #[mcp_server(
        toolset = "tools",
        tool_groups = [DelegatedTools],
        tool_state_fn = delegated_state,
        tool_state_param = (tenant_id: String, "Tenant identifier.")
    )]
    impl ToolsetGroupServer {
        async fn delegated_state(
            &self,
            arguments: Option<&tmcp::Arguments>,
        ) -> ToolResult<DelegatedState> {
            if arguments
                .and_then(|args| args.get::<String>("tenant_id"))
                .as_deref()
                != Some("acme")
            {
                return Err(tmcp::ToolError::new("invalid tenant id"));
            }
            Ok(DelegatedState("toolset:".to_string()))
        }
    }

    #[derive(Debug)]
    struct DelegatingServer {
        prefix: String,
    }

    #[mcp_server(tools = [delegated_echo], tool_state_fn = delegated_state)]
    impl DelegatingServer {
        async fn delegated_state(
            &self,
            arguments: Option<&tmcp::Arguments>,
        ) -> ToolResult<DelegatedState> {
            if arguments
                .and_then(|args| args.get::<String>("message"))
                .as_deref()
                == Some("blocked")
            {
                return Err(tmcp::ToolError::new("message is blocked"));
            }
            Ok(DelegatedState(self.prefix.clone()))
        }
    }

    #[tokio::test]
    async fn delegated_tools_preserve_schema_and_dispatch() {
        let server = DelegatingServer {
            prefix: "state:".to_string(),
        };
        let ctx = TestServerContext::new();

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert_eq!(tools.tools.len(), 1);
        let tool = &tools.tools[0];
        assert_eq!(tool.name, "delegated_echo");
        assert_eq!(
            tool.description.as_deref(),
            Some("Return a message through delegated state.")
        );
        assert_eq!(
            tool.input_schema.0["required"],
            serde_json::json!(["message"])
        );
        assert!(tool.output_schema.is_some());

        let result = server
            .call_tool(
                ctx.ctx(),
                "delegated_echo".to_string(),
                Some(tmcp::Arguments::new().insert("message", "hello")),
            )
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({ "message": "state:hello" }))
        );

        let result = server
            .call_tool(
                ctx.ctx(),
                "delegated_echo".to_string(),
                Some(tmcp::Arguments::new().insert("message", "blocked")),
            )
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        assert_eq!(result.is_error, Some(true));
    }

    #[tokio::test]
    async fn delegated_tool_group_owns_names_schemas_and_dispatch() {
        let server = GroupDelegatingServer {
            prefix: "group:".to_string(),
        };
        let ctx = TestServerContext::new();

        assert_eq!(
            <DelegatedTools as ToolGroup>::NAMES,
            ["delegated_echo", "delegated_upper"]
        );
        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert_eq!(tools.tools.len(), 2);
        assert!(tools.tools.iter().all(|tool| {
            tool.input_schema.required() == Some(vec!["message", "tenant_id"])
                && tool.input_schema.properties().is_some_and(|properties| {
                    properties["tenant_id"]["description"] == "Tenant identifier."
                })
        }));
        assert!(
            tools
                .tools
                .iter()
                .all(|tool| { <DelegatedTools as ToolGroup>::NAMES.contains(&tool.name.as_str()) })
        );

        let result = server
            .call_tool(
                ctx.ctx(),
                "delegated_upper".to_string(),
                Some(
                    tmcp::Arguments::new()
                        .insert("message", "hello")
                        .insert("tenant_id", "acme"),
                ),
            )
            .await
            .unwrap()
            .into_result()
            .expect("immediate group tool response");
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({ "message": "group:HELLO" }))
        );
    }

    #[tokio::test]
    async fn delegated_tool_groups_reject_duplicate_names() {
        let ctx = TestServerContext::new();

        let error = DuplicateGroupServer
            .list_tools(ctx.ctx(), None)
            .await
            .expect_err("duplicate group names must fail");

        assert!(matches!(
            error,
            Error::InvalidConfiguration(message)
                if message == "duplicate tool name `delegated_echo`"
        ));
    }

    #[tokio::test]
    async fn toolset_server_registers_delegated_tool_group() {
        let ctx = TestServerContext::new();
        let server = ToolsetGroupServer::default();

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert_eq!(tools.tools.len(), 2);
        assert!(
            tools
                .tools
                .iter()
                .all(|tool| tool.input_schema.is_required("tenant_id"))
        );
        let result = server
            .call_tool(
                ctx.ctx(),
                "delegated_echo".to_string(),
                Some(
                    tmcp::Arguments::new()
                        .insert("message", "hello")
                        .insert("tenant_id", "acme"),
                ),
            )
            .await
            .unwrap()
            .into_result()
            .expect("immediate toolset group response");
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({ "message": "toolset:hello" }))
        );
    }

    #[mcp_server]
    /// Test server with echo and add tools
    impl TestServer {
        #[tool]
        /// Echo the message
        async fn echo(&self, _ctx: &tmcp::ServerCtx, params: EchoParams) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content(params.message))
        }

        #[tool]
        /// Add two numbers
        async fn add(&self, _ctx: &tmcp::ServerCtx, params: AddParams) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content(format!("{}", params.a + params.b)))
        }

        #[tool]
        /// Multiply two numbers
        async fn multiply(&self, _ctx: &tmcp::ServerCtx, a: f64, b: f64) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content(format!("{}", a * b)))
        }

        #[tool]
        /// Ping the server
        async fn ping(&self, _ctx: &tmcp::ServerCtx) -> ToolResult<PingResponse> {
            Ok(PingResponse {
                message: "pong".to_string(),
            })
        }
    }

    struct DelegatingHandler {
        inner: TestServer,
    }

    #[delegate_server_handler(self.inner)]
    #[async_trait::async_trait]
    impl ServerHandler for DelegatingHandler {
        async fn list_tools(
            &self,
            _context: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListToolsResult> {
            Ok(ListToolsResult::new())
        }
    }

    #[tokio::test]
    async fn delegated_handler_forwards_omitted_methods_and_keeps_overrides() {
        let server = DelegatingHandler { inner: TestServer };
        let ctx = TestServerContext::new();
        let init = server.describe(ctx.ctx()).await.unwrap();
        assert_eq!(init.server_info.as_ref().unwrap().name, "test_server");
        assert!(
            server
                .list_tools(ctx.ctx(), None)
                .await
                .unwrap()
                .tools
                .is_empty()
        );
        let response = server
            .handle_request(ctx.ctx(), ClientRequest::list_tools(None))
            .await
            .unwrap();
        let tools: ListToolsResult = serde_json::from_value(response).unwrap();
        assert!(tools.tools.is_empty());
        let pong = server
            .handle_request(ctx.ctx(), ClientRequest::ping())
            .await
            .unwrap();
        assert_eq!(pong, serde_json::json!({}));
    }

    /// A handler with its own limit for custom requests.
    struct LimitedHandler;

    #[async_trait::async_trait]
    impl ServerHandler for LimitedHandler {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("limited"))
        }

        fn custom_request_limit(&self) -> usize {
            7
        }
    }

    /// A handler that forwards every method.
    struct ForwardingHandler(LimitedHandler);

    #[delegate_server_handler(self.0)]
    #[async_trait::async_trait]
    impl ServerHandler for ForwardingHandler {}

    #[test]
    fn delegated_handler_forwards_the_custom_request_limit() {
        assert_eq!(ForwardingHandler(LimitedHandler).custom_request_limit(), 7);
    }

    #[tokio::test]
    async fn a_generated_tool_list_refuses_every_cursor() {
        let ctx = TestServerContext::new();
        let cursor = || Some(Cursor::from("3"));
        let plain = TestServer.list_tools(ctx.ctx(), cursor()).await;
        assert!(matches!(plain, Err(Error::InvalidParams(_))), "{plain:?}");
        let toolset = ToolsetGroupServer::default()
            .list_tools(ctx.ctx(), cursor())
            .await;
        assert!(
            matches!(toolset, Err(Error::InvalidParams(_))),
            "{toolset:?}"
        );
    }

    #[tokio::test]
    async fn test_initialize() {
        let server = TestServer;
        let ctx = TestServerContext::new();

        let result = server.describe(ctx.ctx()).await.unwrap();

        assert_eq!(TestServer::NAMES, ["echo", "add", "multiply", "ping"]);

        assert_eq!(result.server_info.as_ref().unwrap().name, "test_server");
        assert_eq!(
            result.instructions,
            Some("Test server with echo and add tools".to_string())
        );
        let tools_cap = result.capabilities.tools.expect("tools capability");
        assert_eq!(tools_cap.list_changed, None);
    }

    #[tokio::test]
    async fn test_list_tools() {
        let server = TestServer;
        let ctx = TestServerContext::new();

        let result = server.list_tools(ctx.ctx(), None).await.unwrap();

        assert_eq!(result.tools.len(), 4);
        assert!(
            result
                .tools
                .iter()
                .any(|t| t.name == "echo" && t.description == Some("Echo the message".to_string()))
        );
        assert!(
            result
                .tools
                .iter()
                .any(|t| t.name == "add" && t.description == Some("Add two numbers".to_string()))
        );
        assert!(
            result.tools.iter().any(|t| t.name == "multiply"
                && t.description == Some("Multiply two numbers".to_string()))
        );
        assert!(
            result
                .tools
                .iter()
                .any(|t| t.name == "ping" && t.description == Some("Ping the server".to_string()))
        );
    }

    #[tokio::test]
    async fn test_call_tools() {
        let server = TestServer;
        let ctx = TestServerContext::new();

        // Test echo
        let mut args = HashMap::new();
        args.insert("message".to_string(), serde_json::json!("hello"));

        let result = server
            .call_tool(ctx.ctx(), "echo".to_string(), Some(args.into()))
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        match &result.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "hello"),
            _ => panic!("Expected text content"),
        }

        // Test add
        let mut args = HashMap::new();
        args.insert("a".to_string(), serde_json::json!(3.5));
        args.insert("b".to_string(), serde_json::json!(2.5));

        let result = server
            .call_tool(ctx.ctx(), "add".to_string(), Some(args.into()))
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        match &result.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "6"),
            _ => panic!("Expected text content"),
        }

        // Test multiply
        let mut args = HashMap::new();
        args.insert("a".to_string(), serde_json::json!(3.0));
        args.insert("b".to_string(), serde_json::json!(4.0));

        let result = server
            .call_tool(ctx.ctx(), "multiply".to_string(), Some(args.into()))
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        match &result.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "12"),
            _ => panic!("Expected text content"),
        }

        let result = server
            .call_tool(ctx.ctx(), "ping".to_string(), None)
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({ "message": "pong" }))
        );
    }

    #[tokio::test]
    async fn test_error_handling() {
        let server = TestServer;
        let ctx = TestServerContext::new();

        // Unknown tool
        let err = server
            .call_tool(ctx.ctx(), "unknown".to_string(), None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ToolNotFound(_)));

        // Missing arguments
        let result = server
            .call_tool(ctx.ctx(), "echo".to_string(), None)
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        assert_eq!(result.is_error, Some(true));

        // Invalid arguments
        let mut args = HashMap::new();
        args.insert("a".to_string(), serde_json::json!("not a number"));
        args.insert("b".to_string(), serde_json::json!(2.0));

        let result = server
            .call_tool(ctx.ctx(), "add".to_string(), Some(args.into()))
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        assert_eq!(result.is_error, Some(true));
    }

    // Test for custom initialize function
    #[derive(Debug, Default)]
    struct CustomInitServer;

    #[mcp_server(describe_fn = custom_init)]
    /// Server with custom initialization
    impl CustomInitServer {
        async fn custom_init(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("custom_init_server")
                .with_version("2.0.0")
                .with_tools_list_changed()
                .with_instructions("Custom initialized server"))
        }

        #[tool]
        /// A simple test tool
        async fn test_tool(&self, _ctx: &ServerCtx, params: EchoParams) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content(format!("Custom: {}", params.message)))
        }
    }

    #[tokio::test]
    async fn test_custom_initialize() {
        let server = CustomInitServer;
        let ctx = TestServerContext::new();

        let result = server.describe(ctx.ctx()).await.unwrap();

        // Verify custom initialization was used
        assert_eq!(
            result.server_info.as_ref().unwrap().name,
            "custom_init_server"
        );
        assert_eq!(result.server_info.as_ref().unwrap().version, "2.0.0");
        assert_eq!(
            result.instructions,
            Some("Custom initialized server".to_string())
        );

        // Verify custom capabilities
        let tools_cap = result.capabilities.tools.unwrap();
        assert_eq!(tools_cap.list_changed, Some(true));
    }

    #[tokio::test]
    async fn test_custom_init_with_tools() {
        let server = CustomInitServer;
        let ctx = TestServerContext::new();

        // Verify tools still work with custom init
        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert_eq!(tools.tools.len(), 1);
        assert_eq!(tools.tools[0].name, "test_tool");

        // Test calling the tool
        let mut args = HashMap::new();
        args.insert("message".to_string(), serde_json::json!("test"));

        let result = server
            .call_tool(ctx.ctx(), "test_tool".to_string(), Some(args.into()))
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");

        match &result.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "Custom: test"),
            _ => panic!("Expected text content"),
        }
    }

    #[derive(Debug)]
    struct DynamicResourceServer {
        docs: HashMap<String, String>,
    }

    impl Default for DynamicResourceServer {
        fn default() -> Self {
            Self {
                docs: HashMap::from([(
                    "tmcp://api/echo.d.luau".to_string(),
                    "declare function echo(message: string): string".to_string(),
                )]),
            }
        }
    }

    #[mcp_server(
        resources_fn = list_docs,
        read_resource_fn = read_doc,
        resource_templates_fn = list_doc_templates
    )]
    /// Server with dynamic resources only
    impl DynamicResourceServer {
        async fn list_docs(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListResourcesResult> {
            Ok(
                ListResourcesResult::new().with_resources(self.docs.keys().map(|uri| {
                    Resource::new("Luau API", uri).with_mime_type("application/luau-definitions")
                })),
            )
        }

        async fn read_doc(&self, _ctx: &ServerCtx, uri: String) -> Result<ReadResourceResult> {
            let Some(source) = self.docs.get(&uri) else {
                return Err(Error::ResourceNotFound { uri });
            };

            Ok(
                ReadResourceResult::new().with_content(ResourceContents::Text(
                    TextResourceContents::new(uri, source.clone())
                        .with_mime_type("application/luau-definitions"),
                )),
            )
        }

        async fn list_doc_templates(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListResourceTemplatesResult> {
            Ok(ListResourceTemplatesResult::new().with_resource_template(
                ResourceTemplate::new("Luau API", "tmcp://api/{tool}.d.luau")
                    .with_mime_type("application/luau-definitions"),
            ))
        }
    }

    #[tokio::test]
    async fn test_dynamic_resource_callbacks() {
        let server = DynamicResourceServer::default();
        let ctx = TestServerContext::new();

        let init = server.describe(ctx.ctx()).await.unwrap();

        assert!(init.capabilities.tools.is_none());
        let resources_cap = init.capabilities.resources.unwrap();
        assert_eq!(resources_cap.subscribe, None);
        assert_eq!(resources_cap.list_changed, Some(true));

        let resources = server.list_resources(ctx.ctx(), None).await.unwrap();
        assert_eq!(resources.resources.len(), 1);
        assert_eq!(resources.resources[0].uri, "tmcp://api/echo.d.luau");

        let templates = server
            .list_resource_templates(ctx.ctx(), None)
            .await
            .unwrap();
        assert_eq!(templates.resource_templates.len(), 1);
        assert_eq!(
            templates.resource_templates[0].uri_template,
            "tmcp://api/{tool}.d.luau"
        );

        let doc = server
            .read_resource(ctx.ctx(), "tmcp://api/echo.d.luau".to_string())
            .await
            .unwrap();
        match &doc.contents[0] {
            ResourceContents::Text(text) => {
                assert_eq!(text.text, "declare function echo(message: string): string");
            }
            _ => panic!("Expected text resource"),
        }

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert!(tools.tools.is_empty());
    }

    /// Add the count to the length of the text and of the state.
    #[tool]
    async fn measure(
        state: &DelegatedState,
        text: String,
        #[serde(default)] count: usize,
    ) -> Result<CallToolResult> {
        let total = state.0.len() + text.len() + count;
        Ok(CallToolResult::new().with_text_content(total.to_string()))
    }

    /// Return the state.
    #[tool]
    async fn state_text(
        state: &DelegatedState,
        _ctx: &ServerCtx,
        _params: (),
    ) -> Result<CallToolResponse> {
        let result = CallToolResult::new().with_text_content(state.0.as_str());
        Ok(CallToolResponse::Result(result))
    }

    #[tool_group(state = DelegatedState, tools = [measure, state_text])]
    struct StateTools;

    struct StateServer;

    #[mcp_server(tool_groups = [StateTools], tool_state_fn = resolve)]
    impl StateServer {
        async fn resolve(&self, _: Option<&tmcp::Arguments>) -> ToolResult<DelegatedState> {
            Ok(DelegatedState("abc".to_owned()))
        }
    }

    #[tokio::test]
    async fn delegated_functions_take_flat_and_unit_parameters() {
        let ctx = TestServerContext::new();
        let arguments = tmcp::Arguments::new().insert("text", "four");
        for (name, arguments, text) in [
            ("measure", Some(arguments), "7"),
            ("state_text", None, "abc"),
        ] {
            let response = StateServer
                .call_tool(ctx.ctx(), name.to_owned(), arguments)
                .await
                .unwrap();
            let result = response.into_result().expect("a result");
            assert_eq!(result.text(), Some(text));
        }
    }

    #[derive(Debug, Default)]
    struct FlatAttrServer;

    #[mcp_server]
    /// Server exercising flat-parameter attributes
    impl FlatAttrServer {
        #[tool]
        /// Repeat a label
        async fn label(
            &self,
            /// The label text
            text: String,
            /// Number of repetitions
            #[serde(default)]
            count: i64,
        ) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content(format!("{text}:{count}")))
        }
    }

    #[tokio::test]
    async fn test_flat_param_attrs_reach_schema() {
        let server = FlatAttrServer;
        let ctx = TestServerContext::new();

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        let tool = tools.tools.iter().find(|t| t.name == "label").unwrap();
        let properties = &tool.input_schema.0["properties"];
        assert_eq!(
            properties["text"]["description"],
            serde_json::json!("The label text")
        );
        assert_eq!(
            properties["count"]["description"],
            serde_json::json!("Number of repetitions")
        );
    }

    #[derive(Debug, Default)]
    struct OutcomeServer;

    #[mcp_server]
    /// Server whose tool ends in different ways
    impl OutcomeServer {
        #[tool]
        /// End as the message tells
        async fn end(&self, params: EchoParams) -> ToolResult<PingResponse> {
            match params.message.as_str() {
                "ask" => Err(InputRequiredResult::new().elicit(
                    "name",
                    ElicitRequestParams::form("Name?", ElicitSchema::new()),
                ))?,
                "cancel" => Err(Error::Cancelled {
                    request_id: "1".to_owned(),
                })?,
                _ => Err(tmcp::ToolError::new("unknown end")),
            }
        }
    }

    mod report {
        /// An output that shares its name with a protocol type.
        #[tmcp::tool_result]
        pub struct Task {
            /// The number of steps.
            pub steps: u32,
        }
    }

    #[derive(Debug, Default)]
    struct ShapeServer;

    #[mcp_server]
    /// Server whose tools answer with every kind of result
    impl ShapeServer {
        #[tool(title = "Count steps")]
        /// Count up to a limit
        async fn count(&self, limit: Option<u32>, step: Option<u32>) -> ToolResult<report::Task> {
            let steps = limit.unwrap_or(10) / step.unwrap_or(1);
            Ok(report::Task { steps })
        }

        #[tool]
        /// Start a task
        async fn start(&self, params: EchoParams) -> ToolResult<Task> {
            if params.message.is_empty() {
                return Err(tmcp::ToolError::new("empty message"));
            }
            let task = serde_json::json!({
                "taskId": params.message,
                "status": "working",
                "createdAt": "2026-01-01T00:00:00Z",
                "lastUpdatedAt": "2026-01-01T00:00:00Z",
                "ttlMs": null
            });
            Ok(serde_json::from_value(task).map_err(Error::from)?)
        }

        #[tool]
        /// Answer at once
        async fn answer(&self) -> ToolResult<CallToolResponse> {
            Ok(CallToolResult::new().with_text_content("now").into())
        }
    }

    #[tokio::test]
    async fn a_tool_definition_describes_only_its_own_types() {
        let ctx = TestServerContext::new();
        let tools = ShapeServer.list_tools(ctx.ctx(), None).await.unwrap().tools;
        let [answer, count, start] = tools.as_slice() else {
            panic!("three tools: {tools:?}");
        };
        assert!(answer.output_schema.is_none());
        assert!(start.output_schema.is_none());
        let output = count.output_schema.as_ref().expect("an output schema");
        assert!(output.0["properties"].get("steps").is_some(), "{output:?}");

        assert_eq!(count.title.as_deref(), Some("Count steps"));
        assert!(count.annotations.is_none());
        assert_eq!(count.input_schema.title(), Some("count"));
    }

    #[tokio::test]
    async fn a_tool_can_answer_with_a_task_or_a_tool_error() {
        let ctx = TestServerContext::new();
        let call = async |name: &str, arguments: Option<serde_json::Value>| {
            let arguments = arguments.map(|value| tmcp::Arguments::from_struct(value).unwrap());
            ShapeServer
                .call_tool(ctx.ctx(), name.to_owned(), arguments)
                .await
                .unwrap()
        };
        let started = call("start", Some(serde_json::json!({"message": "t1"}))).await;
        assert!(matches!(started, CallToolResponse::Task(task) if task.task_id == "t1"));
        let answered = call("answer", None).await.into_result().expect("a result");
        assert_eq!(answered.text(), Some("now"));

        // A refusal says why as text only: the output schema of the tool does
        // not describe errors.
        for (arguments, message) in [
            (Some(serde_json::json!({"message": ""})), "empty message"),
            (None, "missing field `message`"),
        ] {
            let refused = call("start", arguments)
                .await
                .into_result()
                .expect("a result");
            assert!(refused.is_error());
            assert_eq!(refused.text(), Some(message));
            assert_eq!(refused.structured_content, None);
        }
    }

    #[tokio::test]
    async fn absent_arguments_are_an_empty_object() {
        let ctx = TestServerContext::new();
        let result = ShapeServer
            .call_tool(ctx.ctx(), "count".to_owned(), None)
            .await
            .unwrap()
            .into_result()
            .expect("a result");
        assert_eq!(result.is_error, None);
        assert_eq!(result.structured_content.unwrap()["steps"], 10);
    }

    #[tokio::test]
    async fn a_tool_result_keeps_the_protocol_outcomes() {
        let ctx = TestServerContext::new();
        let end = async |how: &str| {
            let arguments =
                tmcp::Arguments::from_struct(serde_json::json!({"message": how})).unwrap();
            OutcomeServer
                .call_tool(ctx.ctx(), "end".to_string(), Some(arguments))
                .await
        };
        assert!(matches!(end("ask").await, Err(Error::InputRequired(_))));
        assert!(matches!(end("cancel").await, Err(Error::Cancelled { .. })));
        let result = end("x").await.unwrap().into_result().unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    /// Parameters with a field mirrored into a header.
    #[tmcp::tool_params]
    struct TenantQuery {
        /// The tenant that owns the data.
        #[mcp(header = "Tenant")]
        tenant: String,
        /// The query to run.
        query: String,
    }

    #[derive(Debug, Default)]
    struct HeaderServer;

    #[mcp_server]
    /// Server whose tools mirror parameters into headers
    impl HeaderServer {
        #[tool]
        /// Run a query in a region
        async fn regional(
            &self,
            /// The region to run in
            #[mcp(header = "Region")]
            region: String,
            limit: i64,
        ) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content(format!("{region}:{limit}")))
        }

        #[tool]
        /// Run a query for a tenant
        async fn tenant_query(&self, params: TenantQuery) -> Result<CallToolResult> {
            Ok(CallToolResult::new()
                .with_text_content(format!("{}:{}", params.tenant, params.query)))
        }
    }

    #[tokio::test]
    async fn header_attributes_reach_the_schema() {
        let server = HeaderServer;
        let ctx = TestServerContext::new();
        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        let names: Vec<_> = tools.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["regional", "tenant_query"]);
        let headers = |name: &str| -> Vec<String> {
            let tool = tools.tools.iter().find(|tool| tool.name == name).unwrap();
            tool.header_params()
                .unwrap()
                .iter()
                .map(HeaderParam::header_name)
                .collect()
        };
        assert_eq!(headers("regional"), ["Mcp-Param-Region"]);
        assert_eq!(headers("tenant_query"), ["Mcp-Param-Tenant"]);
        let regional = tools
            .tools
            .iter()
            .find(|tool| tool.name == "regional")
            .unwrap();
        assert_eq!(
            regional.input_schema.0["properties"]["region"]["description"],
            serde_json::json!("The region to run in")
        );
    }

    #[tokio::test]
    async fn test_flat_param_serde_default() {
        let server = FlatAttrServer;
        let ctx = TestServerContext::new();

        let mut args = HashMap::new();
        args.insert("text".to_string(), serde_json::json!("x"));

        let result = server
            .call_tool(ctx.ctx(), "label".to_string(), Some(args.into()))
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        match &result.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "x:0"),
            _ => panic!("Expected text content"),
        }
    }

    mod inner {
        /// Server type defined behind a module path.
        #[derive(Debug, Default)]
        pub struct PathServer;
    }

    #[mcp_server]
    /// Path-qualified server
    impl inner::PathServer {
        #[tool]
        /// Say hello
        async fn hello(&self) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content("hello"))
        }

        #[tool]
        /// Move something
        async fn r#move(&self) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content("moved"))
        }
    }

    #[tokio::test]
    async fn test_path_qualified_impl() {
        let server = inner::PathServer;
        let ctx = TestServerContext::new();

        let init = server.describe(ctx.ctx()).await.unwrap();
        assert_eq!(init.server_info.as_ref().unwrap().name, "path_server");

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert!(tools.tools.iter().any(|t| t.name == "hello"));
        assert!(tools.tools.iter().any(|t| t.name == "move"));

        let result = server
            .call_tool(ctx.ctx(), "move".to_string(), None)
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        match &result.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "moved"),
            _ => panic!("Expected text content"),
        }
    }

    #[derive(Debug, Default)]
    struct UndocumentedServer;

    #[mcp_server]
    impl UndocumentedServer {
        #[tool]
        async fn noop(&self) -> Result<CallToolResult> {
            Ok(CallToolResult::new())
        }
    }

    #[tokio::test]
    async fn test_empty_description_no_instructions() {
        let server = UndocumentedServer;
        let ctx = TestServerContext::new();

        let init = server.describe(ctx.ctx()).await.unwrap();
        assert_eq!(init.instructions, None);
    }

    #[derive(Debug, Default)]
    struct ParagraphServer;

    #[mcp_server]
    /// First paragraph.
    ///
    /// Second paragraph.
    impl ParagraphServer {
        #[tool]
        /// Tool summary.
        ///
        /// Tool details.
        async fn noop(&self) -> Result<CallToolResult> {
            Ok(CallToolResult::new())
        }
    }

    #[tokio::test]
    async fn test_doc_paragraphs_preserved() {
        let server = ParagraphServer;
        let ctx = TestServerContext::new();

        let init = server.describe(ctx.ctx()).await.unwrap();
        assert_eq!(
            init.instructions,
            Some("First paragraph.\n\nSecond paragraph.".to_string())
        );

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert_eq!(
            tools.tools[0].description,
            Some("Tool summary.\n\nTool details.".to_string())
        );
    }

    #[derive(Debug, Default)]
    struct GenericServer<T> {
        marker: PhantomData<T>,
    }

    #[mcp_server]
    /// Generic server
    impl<T: Send + Sync + 'static> GenericServer<T> {
        #[tool]
        /// Echo the message
        async fn echo(&self, params: EchoParams) -> Result<CallToolResult> {
            Ok(CallToolResult::new().with_text_content(params.message))
        }
    }

    #[tokio::test]
    async fn test_generic_impl() {
        let server = GenericServer::<u8>::default();
        let ctx = TestServerContext::new();

        let init = server.describe(ctx.ctx()).await.unwrap();
        assert_eq!(init.server_info.as_ref().unwrap().name, "generic_server");

        let mut args = HashMap::new();
        args.insert("message".to_string(), serde_json::json!("hi"));

        let result = server
            .call_tool(ctx.ctx(), "echo".to_string(), Some(args.into()))
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        match &result.content[0] {
            ContentBlock::Text(text) => assert_eq!(text.text, "hi"),
            _ => panic!("Expected text content"),
        }
    }
    /// Description that an external definition supplies.
    const EXTERNAL_DESCRIPTION: &str = "Echo a message from an external definition.";

    /// Returns the input schema that an external definition supplies.
    fn external_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "message": { "type": "string", "description": "Text to echo." },
            },
            "required": ["message"],
            "additionalProperties": false,
        })
    }

    #[derive(Debug, Default)]
    struct ExternalDefinitionServer;

    #[derive(Debug, Default)]
    /// Server whose tool definition uses associated items.
    struct AssociatedDefinitionServer;

    #[mcp_server]
    impl AssociatedDefinitionServer {
        /// Description supplied by the server type.
        const DESCRIPTION: &'static str = "Echo with an associated definition.";

        /// Schema supplied by the server type.
        fn input_schema() -> serde_json::Value {
            external_schema()
        }
        #[tool(description = Self::DESCRIPTION, input_schema = Self::input_schema())]
        async fn associated_echo(&self, params: EchoParams) -> ToolResult<PingResponse> {
            Ok(PingResponse {
                message: params.message,
            })
        }
    }

    #[tokio::test]
    async fn a_tool_definition_can_refer_to_its_server_type() {
        let server = AssociatedDefinitionServer;
        let ctx = TestServerContext::new();
        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert_eq!(
            tools.tools[0].description.as_deref(),
            Some(AssociatedDefinitionServer::DESCRIPTION)
        );
        assert_eq!(tools.tools[0].input_schema.0, external_schema());
    }

    #[mcp_server]
    /// Server whose tool takes its definition from expressions.
    impl ExternalDefinitionServer {
        #[tool(description = EXTERNAL_DESCRIPTION, input_schema = external_schema())]
        /// This doc comment is not the description.
        async fn external_echo(
            &self,
            _ctx: &ServerCtx,
            params: EchoParams,
        ) -> ToolResult<PingResponse> {
            Ok(PingResponse {
                message: params.message,
            })
        }
    }

    #[tokio::test]
    async fn a_tool_takes_its_description_and_input_schema_from_expressions() {
        let server = ExternalDefinitionServer;
        let ctx = TestServerContext::new();
        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert_eq!(tools.tools.len(), 1);
        let tool = &tools.tools[0];
        assert_eq!(tool.name, "external_echo");
        assert_eq!(tool.description.as_deref(), Some(EXTERNAL_DESCRIPTION));
        assert_eq!(tool.input_schema.0, external_schema());
        assert!(tool.output_schema.is_some(), "the output schema stays");

        let result = server
            .call_tool(
                ctx.ctx(),
                "external_echo".to_string(),
                Some(tmcp::Arguments::new().insert("message", "hello")),
            )
            .await
            .unwrap()
            .into_result()
            .expect("immediate tool response");
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({ "message": "hello" }))
        );
    }

    /// A server that counts its connections with a callback.
    #[derive(Clone, Default)]
    struct ConnectServer {
        /// The number of `on_connect` calls.
        connections: Arc<AtomicUsize>,
    }

    #[mcp_server(connect_fn = connected)]
    impl ConnectServer {
        async fn connected(&self, ctx: &ServerCtx) -> Result<()> {
            assert!(ctx.client_capabilities().is_some());
            self.connections.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        #[tool]
        async fn noop(&self) -> ToolResult {
            Ok(CallToolResult::new())
        }
    }

    #[tokio::test]
    async fn a_connect_callback_runs_once_for_each_connection() {
        let server = ConnectServer::default();
        let connections = Arc::clone(&server.connections);
        let (mut client, _server) = connected_client_and_server(move || server.clone())
            .await
            .expect("connect");
        client.init().await.expect("init");
        client.call_tool("noop", ()).await.expect("call");
        client.call_tool("noop", ()).await.expect("call");
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }
}
