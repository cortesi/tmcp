//! Progressive discovery integration tests.

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use serde_json::json;
    use tmcp::{
        Arguments, Error, Group, GroupConfig, RequestContext, Result, ServerCtx, ServerHandler,
        ToolFuture, ToolResult, ToolSet, Visibility, group, mcp_server,
        schema::{
            CallToolResult, ClientCapabilities, Era, ProtocolVersion, ServerNotification, Tool,
            ToolSchema,
        },
        testutils::TestServerContext,
    };

    #[derive(Debug, Group)]
    struct FileOps;

    #[group]
    impl FileOps {
        #[tool]
        async fn read_file(&self) -> Result<CallToolResult> {
            Ok(CallToolResult::new())
        }
    }

    #[derive(Debug, Group)]
    struct Network;

    #[group]
    impl Network {
        #[tool]
        async fn fetch_url(&self) -> Result<CallToolResult> {
            Ok(CallToolResult::new())
        }
    }

    #[derive(Default)]
    struct AutomationHub {
        tools: ToolSet,
    }

    #[mcp_server(toolset = "tools")]
    impl AutomationHub {
        #[group]
        fn file_ops(&self) -> FileOps {
            FileOps
        }

        #[group]
        fn network(&self) -> Network {
            Network
        }
    }

    /// A group with hooks, a nested group, and a tool that stays visible.
    #[derive(Clone, Group)]
    #[group(on_activate = open, on_deactivate = close)]
    struct Vault {
        /// Whether the hooks left the vault open.
        opened: Arc<AtomicBool>,
    }

    #[group]
    impl Vault {
        async fn open(&self) -> Result<()> {
            self.opened.store(true, Ordering::Relaxed);
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            self.opened.store(false, Ordering::Relaxed);
            Ok(())
        }

        #[tool(always)]
        async fn is_open(&self) -> ToolResult {
            let open = self.opened.load(Ordering::Relaxed);
            Ok(CallToolResult::new().with_text_content(open.to_string()))
        }

        #[group(name = "disk")]
        fn files(&self) -> FileOps {
            FileOps
        }
    }

    #[derive(Default)]
    struct VaultServer {
        tools: ToolSet,
        opened: Arc<AtomicBool>,
    }

    #[mcp_server(toolset = tools)]
    impl VaultServer {
        #[group]
        fn vault(&self) -> Vault {
            Vault {
                opened: self.opened.clone(),
            }
        }
    }

    #[tokio::test]
    async fn nested_groups_route_by_their_segments_and_run_hooks() {
        let server = VaultServer::default();
        let ctx = TestServerContext::new();
        let call = async |name: &str| {
            let response = server.call_tool(ctx.ctx(), name.to_owned(), None).await?;
            Ok::<_, Error>(response.into_result().expect("a result"))
        };
        assert_eq!(call("vault.is_open").await.unwrap().text(), Some("false"));
        assert!(matches!(
            call("vault.disk.read_file").await,
            Err(Error::ToolNotFound(name)) if name == "vault.disk.read_file"
        ));
        call("vault.activate").await.unwrap();
        assert_eq!(call("vault.is_open").await.unwrap().text(), Some("true"));
        call("vault.disk.activate").await.unwrap();
        call("vault.disk.read_file").await.unwrap();
        call("vault.deactivate").await.unwrap();
        assert_eq!(call("vault.is_open").await.unwrap().text(), Some("false"));
        assert!(call("vault.disk.read_file").await.is_err());
    }

    fn ok_handler<'a>(_ctx: &'a ServerCtx, _args: Option<Arguments>) -> ToolFuture<'a> {
        Box::pin(async { Ok(CallToolResult::new()) })
    }

    fn group_config(name: &str, description: &str) -> GroupConfig {
        GroupConfig {
            name: name.to_string(),
            description: description.to_string(),
            parent: None,
            on_activate: None,
            on_deactivate: None,
            show_deactivator: true,
        }
    }

    #[tokio::test]
    async fn test_progressive_activation() {
        let server = AutomationHub::default();
        let ctx = TestServerContext::new();

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert!(tools.tools.iter().any(|t| t.name == "file_ops.activate"));
        assert!(!tools.tools.iter().any(|t| t.name == "file_ops.read_file"));

        let result = server
            .call_tool(ctx.ctx(), "file_ops.read_file".to_string(), None)
            .await;
        assert!(matches!(result, Err(Error::ToolNotFound(_))));

        server
            .call_tool(ctx.ctx(), "file_ops.activate".to_string(), None)
            .await
            .unwrap();

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert!(tools.tools.iter().any(|t| t.name == "file_ops.read_file"));
    }

    #[tokio::test]
    async fn test_mutual_exclusion() {
        let tools = ToolSet::default();
        tools
            .register_group(group_config("mode_a", "Mode A"))
            .unwrap();
        tools
            .register_group(group_config("mode_b", "Mode B"))
            .unwrap();
        tools.register_exclusion(&["mode_a", "mode_b"]).unwrap();

        tools.activate_group("mode_a").await.unwrap();
        assert!(tools.is_group_active("mode_a"));
        assert!(!tools.is_group_active("mode_b"));

        tools.activate_group("mode_b").await.unwrap();
        assert!(!tools.is_group_active("mode_a"));
        assert!(tools.is_group_active("mode_b"));
    }

    #[tokio::test]
    async fn test_hierarchical_groups() {
        let tools = ToolSet::default();
        tools
            .register_group(group_config("database", "Database operations"))
            .unwrap();
        tools
            .register_group(GroupConfig {
                name: "database.write".to_string(),
                description: "Write operations".to_string(),
                parent: Some("database".to_string()),
                on_activate: None,
                on_deactivate: None,
                show_deactivator: true,
            })
            .unwrap();

        let result = tools.activate_group("database.write").await;
        assert!(matches!(result, Err(Error::GroupInactive { .. })));

        tools.activate_group("database").await.unwrap();
        tools.activate_group("database.write").await.unwrap();

        assert!(tools.is_group_active("database"));
        assert!(tools.is_group_active("database.write"));

        tools.deactivate_group("database").await.unwrap();
        assert!(!tools.is_group_active("database"));
        assert!(!tools.is_group_active("database.write"));
    }

    #[tokio::test]
    async fn test_when_visibility() {
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = flag.clone();

        let ctx = TestServerContext::new();
        let tools = ToolSet::default();
        tools
            .register_with_visibility(
                "conditional_tool",
                Tool::new("conditional_tool", ToolSchema::default()),
                Visibility::When(Arc::new(move |_view| flag_clone.load(Ordering::Relaxed))),
                ok_handler,
            )
            .unwrap();

        let visible = tools.list_tools(ctx.ctx(), None).unwrap();
        assert!(!visible.tools.iter().any(|t| t.name == "conditional_tool"));

        flag.store(true, Ordering::Relaxed);

        let visible = tools.list_tools(ctx.ctx(), None).unwrap();
        assert!(visible.tools.iter().any(|t| t.name == "conditional_tool"));
    }

    #[tokio::test]
    async fn test_deactivation() {
        let server = AutomationHub::default();
        let ctx = TestServerContext::new();

        server
            .call_tool(ctx.ctx(), "file_ops.activate".to_string(), None)
            .await
            .unwrap();
        assert!(server.tools.is_group_active("file_ops"));

        server
            .call_tool(ctx.ctx(), "file_ops.deactivate".to_string(), None)
            .await
            .unwrap();
        assert!(!server.tools.is_group_active("file_ops"));

        let tools = server.list_tools(ctx.ctx(), None).await.unwrap();
        assert!(!tools.tools.iter().any(|t| t.name == "file_ops.read_file"));
    }

    #[tokio::test]
    async fn test_activation_hooks() {
        let tools = ToolSet::default();
        let activated = Arc::new(AtomicBool::new(false));
        let flag = activated.clone();

        tools
            .register_group(GroupConfig {
                name: "file_ops".to_string(),
                description: "File operations".to_string(),
                parent: None,
                on_activate: Some(Box::new(move || {
                    let flag = flag.clone();
                    Box::pin(async move {
                        flag.store(true, Ordering::Relaxed);
                        Ok(())
                    })
                })),
                on_deactivate: None,
                show_deactivator: true,
            })
            .unwrap();

        tools.activate_group("file_ops").await.unwrap();
        assert!(activated.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn test_hidden_deactivator() {
        let tools = ToolSet::default();
        let ctx = TestServerContext::new();

        tools
            .register_group(GroupConfig {
                name: "file_ops".to_string(),
                description: "File operations".to_string(),
                parent: None,
                on_activate: None,
                on_deactivate: None,
                show_deactivator: false,
            })
            .unwrap();

        let list = tools.list_tools(ctx.ctx(), None).unwrap();
        assert!(list.tools.iter().any(|t| t.name == "file_ops.activate"));
        assert!(!list.tools.iter().any(|t| t.name == "file_ops.deactivate"));

        tools.activate_group("file_ops").await.unwrap();
        tools.deactivate_group("file_ops").await.unwrap();
    }

    #[tokio::test]
    async fn test_list_groups() {
        let tools = ToolSet::default();
        tools
            .register_group(group_config("file_ops", "File operations"))
            .unwrap();
        tools
            .register_group(group_config("network", "Network operations"))
            .unwrap();

        tools.activate_group("file_ops").await.unwrap();

        let groups = tools.list_groups();
        assert_eq!(groups.len(), 2);

        let file_ops = groups.iter().find(|g| g.name == "file_ops").unwrap();
        assert!(file_ops.active);
        assert_eq!(file_ops.description, "File operations");

        let network = groups.iter().find(|g| g.name == "network").unwrap();
        assert!(!network.active);
    }

    #[tokio::test]
    async fn test_root_not_listed() {
        let tools = ToolSet::default();
        tools
            .register_group(group_config("file_ops", "File operations"))
            .unwrap();
        let groups = tools.list_groups();
        assert!(groups.iter().all(|g| g.name != "root"));
    }

    #[tokio::test]
    async fn test_list_tools_ordering() {
        let ctx = TestServerContext::new();
        let tools = ToolSet::default();
        tools
            .register(
                "b_tool",
                Tool::new("b_tool", ToolSchema::default()),
                ok_handler,
            )
            .unwrap();
        tools
            .register(
                "a_tool",
                Tool::new("a_tool", ToolSchema::default()),
                ok_handler,
            )
            .unwrap();
        let list = tools.list_tools(ctx.ctx(), None).unwrap();
        assert_eq!(list.tools[0].name, "a_tool");
        assert_eq!(list.tools[1].name, "b_tool");
    }

    #[tokio::test]
    async fn test_tool_list_changed_notification() {
        let server = AutomationHub::default();
        let mut ctx = TestServerContext::new();

        server
            .call_tool(ctx.ctx(), "file_ops.activate".to_string(), None)
            .await
            .unwrap();

        let notification = ctx.try_recv_notification().await;
        assert!(matches!(
            notification,
            Some(ServerNotification::ToolListChanged { .. })
        ));
    }

    #[tokio::test]
    async fn test_concurrent_activation() {
        let server = Arc::new(AutomationHub::default());
        let ctx = TestServerContext::new();
        server.list_tools(ctx.ctx(), None).await.unwrap();

        let handles: Vec<_> = (0..10)
            .map(|i| {
                let server = server.clone();
                tokio::spawn(async move {
                    let group = if i % 2 == 0 { "file_ops" } else { "network" };
                    server.tools.activate_group(group).await.unwrap()
                })
            })
            .collect();

        let mut changes = 0;
        for handle in handles {
            changes += usize::from(handle.await.unwrap());
        }

        // Only the first activation of each group is a change.
        assert_eq!(changes, 2);
        assert!(server.tools.is_group_active("file_ops"));
        assert!(server.tools.is_group_active("network"));
    }

    /// Return the context of a modern request on `ctx`.
    fn modern(ctx: &TestServerContext) -> ServerCtx {
        ctx.ctx().with_request_context(RequestContext::modern(
            ProtocolVersion::V2026_07_28,
            ClientCapabilities::default(),
        ))
    }

    #[tokio::test]
    async fn modern_requests_see_the_operator_state_without_activation_tools() {
        let ctx = TestServerContext::new();
        let modern = modern(&ctx);
        let tools = ToolSet::default();
        tools
            .register_group(GroupConfig {
                name: "ops".to_string(),
                description: "Operations".to_string(),
                parent: None,
                on_activate: None,
                on_deactivate: None,
                show_deactivator: true,
            })
            .unwrap();
        tools
            .register_with_visibility(
                "ops.restart",
                Tool::new("ops.restart", ToolSchema::default()),
                Visibility::Group("ops".to_string()),
                ok_handler,
            )
            .unwrap();
        let names = |ctx: &ServerCtx| -> Vec<String> {
            let list = tools.list_tools(ctx, None).unwrap();
            list.tools.into_iter().map(|tool| tool.name).collect()
        };
        assert_eq!(names(ctx.ctx()), ["ops.activate", "ops.deactivate"]);
        assert!(names(&modern).is_empty());
        let refused = tools.visible_handler(&modern, "ops.activate");
        assert!(matches!(refused, Err(Error::ToolNotFound(_))));

        // The operator changes the visible set.
        tools.activate_group("ops").await.unwrap();
        assert_eq!(names(&modern), ["ops.restart"]);
    }

    #[tokio::test]
    async fn visibility_predicates_see_the_request() {
        let ctx = TestServerContext::new();
        let tools = ToolSet::default();
        tools
            .register_with_visibility(
                "modern_only",
                Tool::new("modern_only", ToolSchema::default()),
                Visibility::When(Arc::new(|view| view.context().era() == Era::Modern)),
                ok_handler,
            )
            .unwrap();
        assert!(tools.list_tools(ctx.ctx(), None).unwrap().tools.is_empty());
        assert_eq!(
            tools.list_tools(&modern(&ctx), None).unwrap().tools.len(),
            1
        );
    }

    #[test]
    fn registration_refuses_invalid_tool_names() {
        let tools = ToolSet::default();
        let long = "x".repeat(129);
        for name in ["my tool", "a,b", "gr\u{fc}n", "", long.as_str()] {
            let error = tools
                .register(name, Tool::new(name, ToolSchema::default()), ok_handler)
                .unwrap_err();
            assert!(
                matches!(error, Error::InvalidConfiguration(_)),
                "{name}: {error:?}"
            );
        }
        let longest = "x".repeat(128);
        for name in ["My-tool_2", longest.as_str()] {
            tools
                .register(name, Tool::new(name, ToolSchema::default()), ok_handler)
                .unwrap();
        }
    }

    #[test]
    fn registration_refuses_invalid_header_annotations() {
        let tools = ToolSet::default();
        let schema = ToolSchema(json!({
            "type": "object",
            "properties": {"n": {"type": "number", "x-mcp-header": "N"}}
        }));
        let error = tools
            .register("t", Tool::new("t", schema), ok_handler)
            .unwrap_err();
        assert!(matches!(error, Error::InvalidConfiguration(_)), "{error:?}");
    }
}
