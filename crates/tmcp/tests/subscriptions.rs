//! Subscriptions to change notifications, in both eras.

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;
    use tmcp::{
        Arguments, Client, Group, Result, Server, ServerCtx, ServerHandle, ServerHandler,
        ToolResult, ToolSet, group, mcp_server,
        schema::{
            self, CallToolResponse, CallToolResult, ProtocolVersion, ServerDescription,
            ServerNotification, SubscriptionFilter, SupportedProtocolVersions, subscription_id,
        },
        testutils::{WireConnection, make_duplex_pair},
    };
    use tokio::sync::mpsc;

    /// A server whose `change` tool emits change notifications.
    struct ChangingServer {
        /// Where the server reports the resources that subscriptions follow.
        followed: mpsc::UnboundedSender<Vec<String>>,
    }

    #[async_trait]
    impl ServerHandler for ChangingServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("changing-server")
                .with_tools(Some(true))
                .with_resources(Some(true), Some(true)))
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            _name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            ctx.notify(ServerNotification::prompt_list_changed())?;
            ctx.notify(ServerNotification::resource_updated("file:///b"))?;
            ctx.notify(ServerNotification::resource_updated("file:///a"))?;
            ctx.notify(ServerNotification::tool_list_changed())?;
            Ok(CallToolResponse::result(
                CallToolResult::new().with_text_content("changed"),
            ))
        }

        async fn resource_subscriptions_changed(
            &self,
            _ctx: &ServerCtx,
            uris: &[String],
        ) -> Result<()> {
            drop(self.followed.send(uris.to_vec()));
            Ok(())
        }

        async fn subscribe_resource(&self, _ctx: &ServerCtx, uri: String) -> Result<()> {
            drop(self.followed.send(vec![uri]));
            Ok(())
        }
    }

    /// The dual-era version set.
    fn dual() -> SupportedProtocolVersions {
        SupportedProtocolVersions::new([ProtocolVersion::V2026_07_28, ProtocolVersion::V2025_11_25])
            .unwrap()
    }

    /// Connect a client of `versions` to a dual-era changing server.
    async fn connect(
        versions: SupportedProtocolVersions,
    ) -> (Client, ServerHandle, mpsc::UnboundedReceiver<Vec<String>>) {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let (followed_tx, followed_rx) = mpsc::unbounded_channel();
        let server = ServerHandle::from_stream(
            Server::new(move || ChangingServer {
                followed: followed_tx.clone(),
            })
            .with_protocol_versions(dual()),
            server_reader,
            server_writer,
        )
        .await
        .expect("start server");
        let mut client = Client::new("listening-client", "1.0.0").with_protocol_versions(versions);
        client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        (client, server, followed_rx)
    }

    /// A filter of the tool list and one resource.
    fn filter() -> SubscriptionFilter {
        SubscriptionFilter::default()
            .with_tools_list_changed()
            .with_resource("file:///a")
    }

    /// Return the kind of a change notification, with its URI.
    fn kind(notification: &ServerNotification) -> String {
        match notification {
            ServerNotification::ToolListChanged { .. } => "tools".to_owned(),
            ServerNotification::ResourceUpdated { uri, .. } => format!("updated {uri}"),
            other => format!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn subscriptions_deliver_the_selected_changes_in_both_eras() {
        for versions in [dual(), SupportedProtocolVersions::legacy_only()] {
            let (client, _server, mut followed) = connect(versions).await;
            let mut subscription = client.listen(filter()).await.expect("listen");
            assert_eq!(subscription.accepted().tools_list_changed, Some(true));
            assert_eq!(followed.recv().await.unwrap(), ["file:///a"]);

            client.call_tool("change", json!({})).await.expect("change");
            assert_eq!(
                kind(&subscription.next().await.unwrap()),
                "updated file:///a"
            );
            assert_eq!(kind(&subscription.next().await.unwrap()), "tools");
        }
    }

    #[tokio::test]
    async fn dropping_a_modern_subscription_stops_following_its_resources() {
        let (client, _server, mut followed) = connect(dual()).await;
        let subscription = client.listen(filter()).await.expect("listen");
        assert_eq!(followed.recv().await.unwrap(), ["file:///a"]);
        drop(subscription);
        assert!(followed.recv().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_acknowledgment_opens_the_wire_and_notifications_are_tagged() {
        let mut conn = WireConnection::start_server(
            Server::new(|| ChangingServer {
                followed: mpsc::unbounded_channel().0,
            })
            .with_protocol_versions(dual()),
        )
        .await
        .expect("start server");
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        conn.send(&json!({
            "jsonrpc": "2.0", "id": "sub-1", "method": "subscriptions/listen",
            "params": {"_meta": meta, "notifications": {"toolsListChanged": true, "promptsListChanged": true}}
        }))
        .await;
        let ack = conn.recv().await;
        assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
        assert_eq!(
            ack["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            "sub-1"
        );
        // The server has no prompt list changes, so the acknowledgment omits
        // them.
        assert_eq!(
            ack["params"]["notifications"],
            json!({"toolsListChanged": true})
        );

        conn.send(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"_meta": meta, "name": "change"}
        }))
        .await;
        let change = conn.recv().await;
        assert_eq!(change["method"], "notifications/tools/list_changed");
        let change_meta = change["params"]["_meta"].as_object().cloned();
        assert_eq!(
            subscription_id(change_meta.as_ref()),
            Some(schema::RequestId::String("sub-1".to_owned()))
        );
        assert_eq!(conn.recv().await["id"], 2);
    }

    /// A server whose operator holds a clone of its tools.
    struct OperatedServer {
        /// The tools of the server.
        tools: ToolSet,
    }

    /// Tools for maintenance.
    #[derive(Group)]
    struct Maintenance;

    #[group]
    impl Maintenance {
        #[tool]
        async fn restart(&self) -> ToolResult {
            Ok(CallToolResult::new().with_text_content("restarted"))
        }
    }

    #[mcp_server(toolset = tools)]
    impl OperatedServer {
        #[group]
        fn maintenance(&self) -> Maintenance {
            Maintenance
        }
    }

    #[tokio::test]
    async fn an_operator_reveals_a_group_outside_any_request() {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let tools = ToolSet::default();
        let operator = tools.clone();
        let server = ServerHandle::from_stream(
            Server::new(move || OperatedServer {
                tools: tools.clone(),
            })
            .with_protocol_versions(dual()),
            server_reader,
            server_writer,
        )
        .await
        .expect("start server");
        let mut client = Client::new("client", "1.0.0").with_protocol_versions(dual());
        client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        assert!(client.list_tools(None).await.unwrap().tools.is_empty());
        let mut subscription = client.listen(filter()).await.expect("listen");

        assert!(operator.activate_group("maintenance").await.unwrap());
        server.send_server_notification(&ServerNotification::tool_list_changed());

        let notification = subscription.next().await.expect("a notification");
        assert_eq!(kind(&notification), "tools");
        let list = client.list_tools(None).await.unwrap();
        assert_eq!(list.tools[0].name, "maintenance.restart");
        assert!(!operator.activate_group("maintenance").await.unwrap());
    }
}
