//! Subscriptions to change notifications, in both eras.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Client, Error, Group, Result, Server, ServerCtx, ServerHandle, ServerHandler,
        ToolResult, ToolSet, group, mcp_server,
        schema::{
            self, CallToolResponse, CallToolResult, ServerDescription, ServerNotification,
            SubscriptionFilter, SupportedProtocolVersions, Task, subscription_id,
        },
        testutils::{WireConnection, make_duplex_pair},
    };
    use tokio::{sync::mpsc, time::sleep};

    /// A server whose `change` tool emits change notifications.
    struct ChangingServer {
        /// Where the server reports the resources that subscriptions follow.
        followed: mpsc::UnboundedSender<Vec<String>>,
    }

    #[async_trait]
    impl ServerHandler for ChangingServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("changing-server")
                .with_tools_list_changed()
                .with_resources_subscribe()
                .with_resources_list_changed())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            if let Some(uri) = name.strip_prefix("update ") {
                ctx.notify(ServerNotification::resource_updated(uri))?;
                return Ok(CallToolResult::new().with_text_content("updated").into());
            }
            ctx.notify(ServerNotification::prompt_list_changed())?;
            ctx.notify(ServerNotification::resource_updated("file:///b"))?;
            ctx.notify(ServerNotification::resource_updated("file:///a"))?;
            ctx.notify(ServerNotification::tool_list_changed())?;
            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content("changed"),
            ))
        }

        async fn resource_subscriptions_changed(
            &self,
            _ctx: &ServerCtx,
            uris: &[String],
        ) -> Result<()> {
            if uris.iter().any(|uri| uri == "file:///refused") {
                return Err(Error::InvalidParams("refused".to_owned()));
            }
            if uris == ["file:///slow"] {
                // A second subscription opens meanwhile.
                sleep(Duration::from_secs(1)).await;
            }
            drop(self.followed.send(uris.to_vec()));
            Ok(())
        }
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
            }),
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
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let (client, _server, mut followed) = connect(versions).await;
            let mut subscription = client.listen(filter()).await.expect("listen");
            assert_eq!(subscription.accepted().tools_list_changed, Some(true));
            assert_eq!(followed.recv().await.unwrap(), ["file:///a"]);

            client.call_tool("change", json!({})).await.expect("change");
            assert_eq!(
                kind(&subscription.next().await.unwrap().unwrap()),
                "updated file:///a"
            );
            assert_eq!(kind(&subscription.next().await.unwrap().unwrap()), "tools");
        }
    }

    #[tokio::test]
    async fn dropping_a_modern_subscription_stops_following_its_resources() {
        let (client, _server, mut followed) = connect(SupportedProtocolVersions::default()).await;
        let subscription = client.listen(filter()).await.expect("listen");
        assert_eq!(followed.recv().await.unwrap(), ["file:///a"]);
        drop(subscription);
        assert!(followed.recv().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_acknowledgment_opens_the_wire_and_notifications_are_tagged() {
        let mut conn = WireConnection::start_server(Server::new(|| ChangingServer {
            followed: mpsc::unbounded_channel().0,
        }))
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

    /// Start a changing server on the wire, with its reports.
    async fn wire() -> (WireConnection, mpsc::UnboundedReceiver<Vec<String>>) {
        let (followed_tx, followed_rx) = mpsc::unbounded_channel();
        let conn = WireConnection::start_server(Server::new(move || ChangingServer {
            followed: followed_tx.clone(),
        }))
        .await
        .expect("start server");
        (conn, followed_rx)
    }

    /// Return a modern request of `method` with `params`.
    fn modern(id: i64, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {
                "extensions": {"io.modelcontextprotocol/tasks": {}}
            }
        });
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    /// Return a `subscriptions/listen` request with the filter `notifications`.
    fn listen(id: i64, notifications: &Value) -> Value {
        modern(
            id,
            "subscriptions/listen",
            json!({"notifications": notifications}),
        )
    }

    /// Return a modern call that updates the resource `uri`.
    fn update(id: i64, uri: &str) -> Value {
        modern(id, "tools/call", json!({"name": format!("update {uri}")}))
    }

    #[tokio::test]
    async fn the_acknowledgment_names_only_what_the_server_sends() {
        let (mut conn, _followed) = wire().await;
        conn.send(&listen(
            1,
            &json!({
                "toolsListChanged": true,
                "eventsListChanged": true,
                "taskIds": ["unknown"]
            }),
        ))
        .await;
        let ack = conn.recv().await;
        assert_eq!(
            ack["params"]["notifications"],
            json!({"toolsListChanged": true})
        );
    }

    #[tokio::test]
    async fn a_refused_subscription_leaves_nothing_behind() {
        let (mut conn, mut followed) = wire().await;
        conn.send(&listen(
            1,
            &json!({"resourceSubscriptions": ["file:///refused"]}),
        ))
        .await;
        assert_eq!(conn.recv().await["error"]["code"], -32602);
        conn.send(&listen(2, &json!({"resourceSubscriptions": ["file:///a"]})))
            .await;
        assert_eq!(
            conn.recv().await["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            2
        );
        assert_eq!(followed.recv().await.unwrap(), ["file:///a"]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_handler_hears_of_the_followed_resources_in_order() {
        let (mut conn, mut followed) = wire().await;
        for (id, uri) in [(1, "file:///slow"), (2, "file:///a")] {
            conn.send(&listen(id, &json!({"resourceSubscriptions": [uri]})))
                .await;
        }
        for _ in 0..2 {
            conn.recv().await;
        }
        let mut last = followed.recv().await.unwrap();
        while let Ok(next) = followed.try_recv() {
            last = next;
        }
        assert_eq!(last, ["file:///a", "file:///slow"]);
    }

    #[tokio::test]
    async fn stopping_the_server_closes_its_subscriptions() {
        let (mut conn, _followed) = wire().await;
        conn.send(&listen(1, &json!({"toolsListChanged": true})))
            .await;
        conn.recv().await;
        conn.server.signal_stop();
        let notice = conn.recv().await;
        assert_eq!(notice["method"], "notifications/cancelled");
        assert_eq!(notice["params"]["requestId"], 1);
        let closing = conn.recv().await;
        assert_eq!(closing["id"], 1);
        assert_eq!(
            closing["result"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            1
        );
    }

    #[tokio::test]
    async fn an_update_of_a_sub_resource_reaches_its_followers() {
        let (mut conn, _followed) = wire().await;
        conn.send(&listen(
            1,
            &json!({"resourceSubscriptions": ["file:///dir"]}),
        ))
        .await;
        conn.recv().await;
        conn.send(&update(2, "file:///dirty")).await;
        assert_eq!(conn.recv().await["id"], 2);
        conn.send(&update(3, "file:///dir/a")).await;
        let (first, second) = (conn.recv().await, conn.recv().await);
        let change = if first["id"] == 3 { second } else { first };
        assert_eq!(change["params"]["uri"], "file:///dir/a");
    }

    #[tokio::test]
    async fn a_legacy_client_receives_the_updates_that_it_subscribed_to() {
        let (mut conn, mut followed) = wire().await;
        let legacy = |id: i64, method: &str, params: Value| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        conn.send(&legacy(
            0,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "wire", "version": "1"}
            }),
        ))
        .await;
        conn.recv().await;
        conn.send(&legacy(
            1,
            "resources/subscribe",
            json!({"uri": "file:///a"}),
        ))
        .await;
        assert_eq!(conn.recv().await["id"], 1);
        assert_eq!(followed.recv().await.unwrap(), ["file:///a"]);
        for (id, uri, delivered) in [(2, "file:///b", false), (3, "file:///a", true)] {
            conn.send(&legacy(
                id,
                "tools/call",
                json!({"name": format!("update {uri}")}),
            ))
            .await;
            if delivered {
                assert_eq!(conn.recv().await["params"]["uri"], uri);
            }
            assert_eq!(conn.recv().await["id"], id);
        }
        conn.send(&legacy(
            4,
            "resources/unsubscribe",
            json!({"uri": "file:///a"}),
        ))
        .await;
        assert_eq!(conn.recv().await["id"], 4);
        assert!(followed.recv().await.unwrap().is_empty());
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
            }),
            server_reader,
            server_writer,
        )
        .await
        .expect("start server");
        let mut client = Client::new("client", "1.0.0");
        client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        assert!(client.list_tools(None).await.unwrap().tools.is_empty());
        let mut subscription = client.listen(filter()).await.expect("listen");

        assert!(operator.activate_group("maintenance").await.unwrap());
        server.send_server_notification(&ServerNotification::tool_list_changed());

        let notification = subscription.next().await.unwrap().unwrap();
        assert_eq!(kind(&notification), "tools");
        let list = client.list_tools(None).await.unwrap();
        assert_eq!(list.tools[0].name, "maintenance.restart");
        assert!(!operator.activate_group("maintenance").await.unwrap());
    }

    /// A server with one task.
    struct OneTask;

    #[async_trait]
    impl ServerHandler for OneTask {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("one-task").with_tasks())
        }

        async fn get_task(&self, _ctx: &ServerCtx, task_id: String) -> Result<Task> {
            if task_id == "mine" {
                Ok(serde_json::from_value(json!({
                    "taskId": task_id,
                    "status": "working",
                    "createdAt": "2026-07-28T00:00:00Z",
                    "lastUpdatedAt": "2026-07-28T00:00:00Z",
                    "ttlMs": null
                }))?)
            } else {
                Err(Error::InvalidParams("no such task".to_owned()))
            }
        }
    }

    #[tokio::test]
    async fn a_subscription_takes_only_the_tasks_that_the_client_may_read() {
        let mut conn = WireConnection::start(|| OneTask).await.expect("start");
        conn.send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen",
            "params": {
                "notifications": {"taskIds": ["mine", "other"]},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities":
                        {"extensions": {"io.modelcontextprotocol/tasks": {}}}
                }
            }
        }))
        .await;
        let opened = conn.recv().await;
        assert_eq!(
            opened["params"]["notifications"]["taskIds"],
            json!(["mine"]),
            "{opened}"
        );
    }
}
