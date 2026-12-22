//! The Tasks extension: task handles, polling, input rounds, cancellation,
//! and task subscriptions.

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        future::pending,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use async_trait::async_trait;
    use serde_json::json;
    use tmcp::{
        Arguments, Client, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx,
        ServerHandle, ServerHandler, TaskStore, delegate_server_handler, inspect_server,
        mcp_server,
        schema::{
            CallToolResponse, CallToolResult, ClientCapabilities, ElicitRequestParams,
            ElicitResult, ElicitSchema, ElicitValue, Era, InputResponses, ServerDescription,
            ServerNotification, SubscriptionFilter, SupportedProtocolVersions, TASKS_EXTENSION,
            Task, TaskState, TaskStatus,
        },
        testutils::make_duplex_pair,
    };
    use tokio::sync::{mpsc, oneshot};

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
            Ok(ServerDescription::new("task-server").with_tools())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            match name.as_str() {
                // Answers with a task when it can, and else at once.
                "greet" if !ctx.accepts_tasks() => Ok(CallToolResponse::Result(
                    CallToolResult::new().with_text_content("Hello, at once"),
                )),
                "greet" => {
                    let task = self.tasks.spawn(ctx, |task| async move {
                        let answer = task.elicit(form()).await?;
                        let name = answer.content.and_then(|mut form| form.remove("name"));
                        let Some(ElicitValue::String(name)) = name else {
                            return Err(Error::InvalidParams("no name".to_owned()));
                        };
                        Ok(CallToolResult::new().with_text_content(format!("Hello, {name}")))
                    })?;
                    Ok(CallToolResponse::Task(task))
                }
                "wait" => {
                    let started = self.started.clone();
                    let task = self.tasks.spawn(ctx, |task| async move {
                        started.send(task.id().to_owned()).ok();
                        pending().await
                    })?;
                    Ok(CallToolResponse::Task(task))
                }
                "fail" => {
                    let task = self.tasks.spawn(ctx, |_task| async {
                        Err(Error::ToolNotFound("the tool is gone".to_owned()))
                    })?;
                    Ok(CallToolResponse::Task(task))
                }
                // The same body, directly or as a task.
                "refuse" => {
                    let refuse = async || Err(Error::InvalidParams("bad input".to_owned()));
                    if ctx.accepts_tasks() {
                        Ok(self.tasks.spawn(ctx, move |_task| refuse())?.into())
                    } else {
                        refuse().await.map(CallToolResult::into)
                    }
                }
                // A task that the store never made, for any request.
                "rogue" => {
                    let now = "2026-01-01T00:00:00Z";
                    Ok(Task::new("rogue", TaskState::Working, now, now).into())
                }
                _ => Err(Error::ToolNotFound(name)),
            }
        }

        fn tasks(&self) -> Option<&TaskStore> {
            Some(&self.tasks)
        }
    }

    /// An elicitation form that asks for a name.
    fn form() -> ElicitRequestParams {
        ElicitRequestParams::form("name?", ElicitSchema::new())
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

    /// The capabilities of a client that accepts tasks.
    fn accepting() -> ClientCapabilities {
        ClientCapabilities::default()
            .with_elicitation()
            .with_tasks()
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
            }),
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
        let (client, _server, _started) =
            connect(SupportedProtocolVersions::default(), accepting()).await;
        assert_eq!(client.era(), Some(Era::Modern));
        let response = client
            .call_tool("greet", json!({}))
            .response()
            .await
            .expect("call");
        let CallToolResponse::Task(created) = response else {
            panic!("expected a task, got {response:?}");
        };
        assert_eq!(created.task_id.len(), 32);
        let result = client.await_task(&created.task_id).await.expect("task");
        assert_eq!(result.text(), Some("Hello, tasks"));

        let done = client.get_task(&created.task_id).await.expect("get");
        assert_eq!(done.status(), TaskStatus::Completed);

        // `call_tool` waits for the task on its own.
        let result = client.call_tool("greet", json!({})).await.expect("call");
        assert_eq!(result.text(), Some("Hello, tasks"));
    }

    #[tokio::test]
    async fn a_failed_task_is_its_json_rpc_error() {
        let (client, _server, _started) =
            connect(SupportedProtocolVersions::default(), accepting()).await;
        let error = client.call_tool("fail", json!({})).await.unwrap_err();
        assert!(
            matches!(&error, Error::InvalidParams(message) if message.contains("is gone")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_refused_argument_is_the_same_tool_error_with_and_without_a_task() {
        let mut results = Vec::new();
        for capabilities in [accepting(), ClientCapabilities::default()] {
            let (client, _server, _started) =
                connect(SupportedProtocolVersions::default(), capabilities).await;
            let result = client.call_tool("refuse", json!({})).await.expect("call");
            assert!(result.is_error());
            results.push(result);
        }
        assert_eq!(results[0].text(), results[1].text());
        assert_eq!(results[0].structured_content, results[1].structured_content);
    }

    #[tokio::test]
    async fn a_store_declares_the_extension_to_modern_clients() {
        for (versions, declared) in [
            (SupportedProtocolVersions::default(), true),
            (SupportedProtocolVersions::legacy_only(), false),
        ] {
            let (client, _server, _started) = connect(versions, accepting()).await;
            let capabilities = &client.server().expect("connected").capabilities;
            assert_eq!(capabilities.supports_extension(TASKS_EXTENSION), declared);
        }
        let (started, _) = mpsc::unbounded_channel();
        let tasks = TaskStore::new();
        let api = inspect_server(&TaskServer { tasks, started }).await;
        let capabilities = api.expect("inspect").server.capabilities;
        assert!(capabilities.supports_extension(TASKS_EXTENSION));
    }

    #[tokio::test]
    async fn a_cancelled_task_ends_cancelled() {
        let (client, _server, mut started) =
            connect(SupportedProtocolVersions::default(), accepting()).await;
        let CallToolResponse::Task(created) = client
            .call_tool("wait", json!({}))
            .response()
            .await
            .expect("call")
        else {
            panic!("expected a task");
        };
        let id = created.task_id;
        assert_eq!(started.recv().await.as_deref(), Some(id.as_str()));
        client.cancel_task(&id).await.expect("cancel");
        let error = client.await_task(&id).await.unwrap_err();
        assert!(matches!(error, Error::Cancelled { .. }), "{error:?}");
    }

    #[tokio::test]
    async fn task_subscriptions_receive_the_status_changes() {
        let (client, _server, mut started) =
            connect(SupportedProtocolVersions::default(), accepting()).await;
        let CallToolResponse::Task(created) = client
            .call_tool("wait", json!({}))
            .response()
            .await
            .expect("call")
        else {
            panic!("expected a task");
        };
        let id = created.task_id;
        let mut subscription = client
            .listen(SubscriptionFilter::default().with_task(id.clone()))
            .await
            .expect("listen");
        assert_eq!(subscription.accepted().task_ids, Some(vec![id.clone()]));
        assert_eq!(started.recv().await.as_deref(), Some(id.as_str()));
        client.cancel_task(&id).await.expect("cancel");
        loop {
            match subscription.next().await {
                Some(Ok(ServerNotification::TaskStatus { params }))
                    if params.status() == TaskStatus::Cancelled =>
                {
                    assert_eq!(params.task_id, id);
                    break;
                }
                Some(Ok(ServerNotification::TaskStatus { .. })) => {}
                other => panic!("expected a task status, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_client_without_the_extension_gets_no_task() {
        let (client, _server, _started) = connect(
            SupportedProtocolVersions::default(),
            ClientCapabilities::default().with_elicitation(),
        )
        .await;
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
        let (client, _server, _started) =
            connect(SupportedProtocolVersions::default(), accepting()).await;
        let error = client.get_task("unknown").await.unwrap_err();
        assert!(matches!(error, Error::InvalidParams(_)), "{error:?}");
    }

    /// The state of a server that the macro generates.
    struct MacroState {
        /// The tasks of the server.
        tasks: TaskStore,
    }

    /// A server that names its store as a field.
    struct FieldServer {
        /// The tasks of the server.
        tasks: TaskStore,
    }

    #[mcp_server(tasks = tasks)]
    impl FieldServer {
        #[tool]
        async fn work(&self, ctx: &ServerCtx) -> Result<Task> {
            self.tasks.spawn(ctx, |_task| async {
                Ok(CallToolResult::new().with_text_content("field"))
            })
        }
    }

    /// A server that names its store with an expression.
    struct ExpressionServer {
        /// The shared state of the server.
        state: Arc<MacroState>,
    }

    #[mcp_server(tasks = self.state.tasks)]
    impl ExpressionServer {
        #[tool]
        async fn work(&self, ctx: &ServerCtx) -> Result<Task> {
            self.state.tasks.spawn(ctx, |_task| async {
                Ok(CallToolResult::new().with_text_content("expression"))
            })
        }
    }

    /// Connect a client that accepts tasks to a server with `handler`.
    async fn connect_to<H: ServerHandler + 'static>(
        handler: impl Fn() -> H + Send + Sync + 'static,
    ) -> (Client<Answering>, ServerHandle) {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let server = ServerHandle::from_stream(Server::new(handler), server_reader, server_writer)
            .await
            .expect("start server");
        let mut client = Client::new("task-client", "1.0.0")
            .with_capabilities(accepting())
            .with_handler(Answering);
        client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        (client, server)
    }

    #[tokio::test]
    async fn the_macro_serves_tasks_from_the_store_that_it_names() {
        let tasks = TaskStore::new().with_poll_interval(Duration::from_millis(10));
        let state = Arc::new(MacroState {
            tasks: tasks.clone(),
        });
        let field = connect_to(move || FieldServer {
            tasks: tasks.clone(),
        })
        .await;
        let expression = connect_to(move || ExpressionServer {
            state: Arc::clone(&state),
        })
        .await;
        for ((client, _server), text) in [(field, "field"), (expression, "expression")] {
            let capabilities = &client.server().expect("connected").capabilities;
            assert!(capabilities.supports_extension(TASKS_EXTENSION));
            let result = client.call_tool("work", ()).await.expect("call");
            assert_eq!(result.text(), Some(text));
        }
    }

    /// One job of a [`JobServer`].
    struct Job {
        /// The state of the job.
        task: Task,
        /// Tells the work to stop, until it has been told.
        cancel: Option<oneshot::Sender<()>>,
    }

    /// The jobs of a [`JobServer`], by task ID.
    type Jobs = Arc<Mutex<HashMap<String, Job>>>;

    /// A server that keeps its own jobs. The work of a job sees its
    /// cancellation, and ends the job after its cleanup.
    struct JobServer {
        /// The jobs.
        jobs: Jobs,
        /// Lets the cleanup of a cancelled job finish.
        cleanup: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    }

    #[mcp_server]
    impl JobServer {
        /// Apply `action` to the job of a task.
        fn job<T>(&self, task_id: &str, action: impl FnOnce(&mut Job) -> T) -> Result<T> {
            let mut jobs = self.jobs.lock().unwrap();
            let job = jobs
                .get_mut(task_id)
                .ok_or_else(|| Error::InvalidParams(format!("unknown task {task_id}")))?;
            Ok(action(job))
        }

        #[tool]
        async fn start(&self, ctx: &ServerCtx) -> Result<CallToolResponse> {
            if !ctx.accepts_tasks() {
                return Ok(CallToolResult::new().with_text_content("at once").into());
            }
            let now = "2026-01-01T00:00:00Z";
            let task = Task::new("job-1", TaskState::Working, now, now);
            let (cancel, cancelled) = oneshot::channel();
            self.jobs.lock().unwrap().insert(
                task.task_id.clone(),
                Job {
                    task: task.clone(),
                    cancel: Some(cancel),
                },
            );
            let cleanup = self.cleanup.lock().unwrap().take().expect("one job");
            let (jobs, ctx, id) = (Arc::clone(&self.jobs), ctx.clone(), task.task_id.clone());
            tokio::spawn(async move {
                cancelled.await.ok();
                cleanup.await.ok();
                let task = {
                    let mut jobs = jobs.lock().unwrap();
                    let job = jobs.get_mut(&id).expect("the job stays");
                    let result = CallToolResult::new().with_text_content("cleaned up");
                    job.task.state = TaskState::completed(result).expect("a result");
                    job.task.clone()
                };
                ctx.notify(ServerNotification::task_status(task)).ok();
            });
            Ok(task.into())
        }
    }

    /// Serves the jobs of a [`JobServer`] as tasks.
    struct JobTasks(JobServer);

    #[delegate_server_handler(self.0)]
    #[async_trait]
    impl ServerHandler for JobTasks {
        async fn describe(&self, ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(self.0.describe(ctx).await?.with_tasks())
        }

        async fn get_task(&self, _ctx: &ServerCtx, task_id: String) -> Result<Task> {
            self.0.job(&task_id, |job| job.task.clone())
        }

        async fn update_task(
            &self,
            _ctx: &ServerCtx,
            task_id: String,
            _responses: InputResponses,
        ) -> Result<()> {
            self.0.job(&task_id, |_| ())
        }

        async fn cancel_task(&self, _ctx: &ServerCtx, task_id: String) -> Result<()> {
            self.0.job(&task_id, |job| {
                if let Some(cancel) = job.cancel.take() {
                    cancel.send(()).ok();
                }
            })
        }
    }

    #[tokio::test]
    async fn a_server_with_its_own_jobs_cancels_them_cooperatively() {
        let (finish_cleanup, cleanup) = oneshot::channel();
        let cleanup = Arc::new(Mutex::new(Some(cleanup)));
        let jobs = Jobs::default();
        let (client, _server) = connect_to(move || {
            JobTasks(JobServer {
                jobs: Arc::clone(&jobs),
                cleanup: Arc::clone(&cleanup),
            })
        })
        .await;
        let CallToolResponse::Task(created) = client
            .call_tool("start", ())
            .response()
            .await
            .expect("call")
        else {
            panic!("expected a task");
        };
        let id = created.task_id;
        let mut subscription = client
            .listen(SubscriptionFilter::default().with_task(id.clone()))
            .await
            .expect("listen");
        client.cancel_task(&id).await.expect("cancel");
        client
            .update_task(&id, InputResponses::default())
            .await
            .expect("update");
        let task = client.get_task(&id).await.expect("get");
        assert_eq!(task.status(), TaskStatus::Working);

        finish_cleanup.send(()).expect("the job waits");
        let Some(Ok(ServerNotification::TaskStatus { params })) = subscription.next().await else {
            panic!("expected a task status");
        };
        assert_eq!(params.status(), TaskStatus::Completed);
        let result = client.await_task(&id).await.expect("await");
        assert_eq!(result.text(), Some("cleaned up"));
    }

    #[tokio::test]
    async fn a_reconnected_client_follows_its_task() {
        let tasks = TaskStore::new().with_poll_interval(Duration::from_millis(10));
        let (started, mut starts) = mpsc::unbounded_channel();
        let handler = move || TaskServer {
            tasks: tasks.clone(),
            started: started.clone(),
        };
        let (first, first_server) = connect_to(handler.clone()).await;
        let CallToolResponse::Task(created) =
            first.call_tool("wait", ()).response().await.expect("call")
        else {
            panic!("expected a task");
        };
        starts.recv().await.expect("the work started");
        drop(first);
        first_server.join().await.ok();

        let (second, _server) = connect_to(handler).await;
        let id = created.task_id;
        let filter = SubscriptionFilter::default()
            .with_task(id.clone())
            .with_task("unknown");
        let mut subscription = second.listen(filter).await.expect("listen");
        assert_eq!(subscription.accepted().task_ids, Some(vec![id.clone()]));
        second.cancel_task(&id).await.expect("cancel");
        let Some(Ok(ServerNotification::TaskStatus { params })) = subscription.next().await else {
            panic!("expected a task status");
        };
        assert_eq!(params.status(), TaskStatus::Cancelled);
    }
}
