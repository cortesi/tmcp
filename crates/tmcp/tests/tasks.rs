//! The Tasks extension: task handles, polling, input rounds, cancellation,
//! and task subscriptions.

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, time::Duration};

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Client, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx,
        ServerHandle, ServerHandler, TaskStore,
        schema::{
            CallToolResponse, CallToolResult, ClientCapabilities, CreateTaskResult, DetailedTask,
            ElicitRequestFormParams, ElicitRequestParams, ElicitResult, ElicitSchema, ElicitValue,
            Era, InputRequest, InputRequests, InputResponses, ProtocolVersion, ServerDescription,
            ServerNotification, SubscriptionFilter, SupportedProtocolVersions, TASKS_EXTENSION,
            Task, TaskStatus,
        },
        testutils::make_duplex_pair,
    };
    use tokio::sync::mpsc;

    /// A server whose tools run as tasks.
    struct TaskServer {
        /// The tasks of the server.
        tasks: TaskStore,
        /// Where the `wait` task reports that it started.
        started: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl ServerHandler for TaskServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("task-server")
                .with_tools(None)
                .with_extension(TASKS_EXTENSION, json!({})))
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            match name.as_str() {
                // Answers with a task when it can, and else at once.
                "greet" if !ctx.accepts_tasks() => Ok(CallToolResponse::result(
                    CallToolResult::new().with_text_content("Hello, at once"),
                )),
                "greet" => {
                    let task = self.tasks.spawn(ctx, |task| async move {
                        let mut requests = InputRequests::default();
                        requests.insert("name", InputRequest::Elicit(Box::new(form())));
                        let answers = task.ask(requests).await?;
                        let name = answers
                            .elicit("name")
                            .and_then(|answer| answer.ok())
                            .and_then(|answer| answer.content)
                            .and_then(|content| content.get("name").cloned());
                        let Some(ElicitValue::String(name)) = name else {
                            return Err(Error::InvalidParams("no name".to_owned()));
                        };
                        Ok(CallToolResult::new().with_text_content(format!("Hello, {name}")))
                    })?;
                    Ok(CallToolResponse::task(task))
                }
                "wait" => {
                    let started = self.started.clone();
                    let task = self.tasks.spawn(ctx, |task| async move {
                        started.send(task.id().to_owned()).ok();
                        task.cancelled().await;
                        Ok(CallToolResult::new())
                    })?;
                    Ok(CallToolResponse::task(task))
                }
                "fail" => {
                    let task = self.tasks.spawn(ctx, |_task| async move {
                        Err::<CallToolResult, _>(Error::InvalidParams("bad input".to_owned()))
                    })?;
                    Ok(CallToolResponse::task(task))
                }
                // A task that the store never made, for any request.
                "rogue" => Ok(CallToolResponse::task(CreateTaskResult::new(Task {
                    task_id: "rogue".to_owned(),
                    status: TaskStatus::Working,
                    status_message: None,
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    last_updated_at: "2026-01-01T00:00:00Z".to_owned(),
                    ttl_ms: None,
                    poll_interval_ms: None,
                }))),
                _ => Err(Error::ToolNotFound(name)),
            }
        }

        async fn get_task(&self, ctx: &ServerCtx, task_id: String) -> Result<DetailedTask> {
            self.tasks.get(ctx, &task_id)
        }

        async fn update_task(
            &self,
            ctx: &ServerCtx,
            task_id: String,
            input_responses: InputResponses,
        ) -> Result<()> {
            self.tasks.update(ctx, &task_id, input_responses)
        }

        async fn cancel_task(&self, ctx: &ServerCtx, task_id: String) -> Result<()> {
            self.tasks.cancel(ctx, &task_id)
        }
    }

    /// An elicitation form that asks for a name.
    fn form() -> ElicitRequestParams {
        ElicitRequestParams::Form(ElicitRequestFormParams {
            mode: None,
            message: "name?".to_owned(),
            requested_schema: ElicitSchema {
                schema: None,
                schema_type: "object".to_owned(),
                properties: HashMap::new(),
                required: None,
            },
            _meta: None,
        })
    }

    /// A client that answers elicitation with a name.
    struct Answering;

    #[async_trait]
    impl ClientHandler for Answering {
        async fn elicit(
            &self,
            _ctx: &ClientCtx,
            _params: ElicitRequestParams,
        ) -> Result<ElicitResult> {
            Ok(
                serde_json::from_value(json!({"action": "accept", "content": {"name": "tasks"}}))
                    .unwrap(),
            )
        }
    }

    /// The dual-era version set.
    fn dual() -> SupportedProtocolVersions {
        SupportedProtocolVersions::new([ProtocolVersion::V2026_07_28, ProtocolVersion::V2025_11_25])
            .unwrap()
    }

    /// The capabilities of a client that accepts tasks.
    fn accepting() -> ClientCapabilities {
        ClientCapabilities::default()
            .with_elicitation()
            .with_extension(TASKS_EXTENSION, json!({}))
    }

    /// Connect a client of `versions` and `capabilities` to a task server.
    async fn connect(
        versions: SupportedProtocolVersions,
        capabilities: ClientCapabilities,
    ) -> (
        Client<Answering>,
        ServerHandle,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let (started_tx, started) = mpsc::unbounded_channel();
        let tasks = TaskStore::new().with_poll_interval(Duration::from_millis(10));
        let server = ServerHandle::from_stream(
            Server::new(move || TaskServer {
                tasks: tasks.clone(),
                started: started_tx.clone(),
            })
            .with_protocol_versions(dual()),
            server_reader,
            server_writer,
        )
        .await
        .expect("start server");
        let mut client = Client::new("task-client", "1.0.0")
            .with_capabilities(capabilities)
            .with_handler(Answering)
            .with_protocol_versions(versions);
        client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        (client, server, started)
    }

    #[tokio::test]
    async fn a_task_runs_an_input_round_and_completes() {
        let (client, _server, _started) = connect(dual(), accepting()).await;
        assert_eq!(client.era(), Some(Era::Modern));
        let response = client
            .call_tool_response("greet", json!({}))
            .await
            .expect("call");
        let CallToolResponse::Task(created) = response else {
            panic!("expected a task, got {response:?}");
        };
        assert_eq!(created.task.task_id.len(), 32);
        let result = client
            .await_task(&created.task.task_id)
            .await
            .expect("task");
        assert_eq!(result.text(), Some("Hello, tasks"));

        let done = client.get_task(&created.task.task_id).await.expect("get");
        assert_eq!(done.task.status, TaskStatus::Completed);
        assert!(done.input_requests.is_none());

        // `call_tool` waits for the task on its own.
        let result = client.call_tool("greet", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Hello, tasks"));
    }

    #[tokio::test]
    async fn a_failed_task_is_its_json_rpc_error() {
        let (client, _server, _started) = connect(dual(), accepting()).await;
        let error = client.call_tool("fail", json!({})).await.unwrap_err();
        assert!(matches!(error, Error::InvalidParams(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_cancelled_task_ends_cancelled() {
        let (client, _server, mut started) = connect(dual(), accepting()).await;
        let CallToolResponse::Task(created) = client
            .call_tool_response("wait", json!({}))
            .await
            .expect("call")
        else {
            panic!("expected a task");
        };
        let id = created.task.task_id;
        assert_eq!(started.recv().await.as_deref(), Some(id.as_str()));
        client.cancel_task(&id).await.expect("cancel");
        let error = client.await_task(&id).await.unwrap_err();
        assert!(matches!(error, Error::Cancelled { .. }), "{error:?}");
    }

    #[tokio::test]
    async fn task_subscriptions_receive_the_status_changes() {
        let (client, _server, mut started) = connect(dual(), accepting()).await;
        let CallToolResponse::Task(created) = client
            .call_tool_response("wait", json!({}))
            .await
            .expect("call")
        else {
            panic!("expected a task");
        };
        let id = created.task.task_id;
        let mut subscription = client
            .listen(SubscriptionFilter::default().with_task(id.clone()))
            .await
            .expect("listen");
        assert_eq!(subscription.accepted().task_ids, Some(vec![id.clone()]));
        assert_eq!(started.recv().await.as_deref(), Some(id.as_str()));
        client.cancel_task(&id).await.expect("cancel");
        loop {
            match subscription.next().await {
                Some(ServerNotification::TaskStatus { params })
                    if params.task.status == TaskStatus::Cancelled =>
                {
                    assert_eq!(params.task.task_id, id);
                    break;
                }
                Some(ServerNotification::TaskStatus { .. }) => {}
                other => panic!("expected a task status, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_client_without_the_extension_gets_no_task() {
        let (client, _server, _started) =
            connect(dual(), ClientCapabilities::default().with_elicitation()).await;
        let result = client.call_tool("greet", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Hello, at once"));

        for tool in ["wait", "rogue"] {
            let error = client.call_tool(tool, json!({})).await.unwrap_err();
            let Error::MissingClientCapability(missing) = &error else {
                panic!("{tool}: {error:?}");
            };
            assert!(missing.supports_extension(TASKS_EXTENSION));
        }
        let error = client.get_task("any").await.unwrap_err();
        assert!(
            matches!(error, Error::MissingClientCapability(_)),
            "{error:?}"
        );
        let error = client
            .listen(SubscriptionFilter::default().with_task("any"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::MissingClientCapability(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn legacy_connections_never_see_tasks() {
        let (client, _server, _started) =
            connect(SupportedProtocolVersions::legacy_only(), accepting()).await;
        assert_eq!(client.era(), Some(Era::Legacy));
        let result = client.call_tool("greet", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Hello, at once"));
        let error = client.call_tool("rogue", json!({})).await.unwrap_err();
        assert!(
            matches!(error, Error::MissingClientCapability(_)),
            "{error:?}"
        );
        let error = client.get_task("any").await.unwrap_err();
        assert!(matches!(error, Error::MethodNotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn an_unknown_task_is_invalid_params() {
        let (client, _server, _started) = connect(dual(), accepting()).await;
        let error = client.get_task("unknown").await.unwrap_err();
        assert!(matches!(error, Error::InvalidParams(_)), "{error:?}");
        let value: Value = serde_json::to_value(TaskStatus::InputRequired).unwrap();
        assert_eq!(value, "input_required");
    }
}
