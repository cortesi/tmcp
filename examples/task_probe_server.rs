//! Stdio MCP server for probing support of the Tasks extension.
//!
//! The server is small and deterministic, so that an MCP host can be checked
//! for the whole task flow: a `tools/call` answered with a task handle, then
//! `tasks/get` polls, an `input_required` round through `tasks/update`, and
//! `tasks/cancel`. A client that does not declare the extension, or a legacy
//! connection, gets the result at once instead.
//!
//! Run with:
//!   cargo run --example task_probe_server -- --log /tmp/task-probe.jsonl

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::Duration,
};

use clap::Parser;
use serde_json::{Value, json};
use tmcp::{
    Error, Result, Server, ServerCtx, TaskHandle, TaskStore, mcp_server,
    schema::{
        CallToolResponse, CallToolResult, DetailedTask, ElicitRequestFormParams,
        ElicitRequestParams, ElicitSchema, InputRequest, InputRequests, InputResponses,
        ProtocolVersion, SupportedProtocolVersions,
    },
    tool_params,
};

/// Input accepted by the task probe tool.
#[derive(Debug)]
#[tool_params]
struct ProbeParams {
    /// Token echoed in the final task result.
    token: String,
    /// Ask the client to confirm before the task completes.
    #[serde(default)]
    confirm: bool,
}

/// Task probe server state.
struct TaskProbeServer {
    /// The tasks of the server.
    tasks: TaskStore,
    /// Optional JSONL request log.
    log: Option<Mutex<File>>,
}

#[mcp_server(
    name = "task_probe_server",
    get_task_fn = get_task,
    update_task_fn = update_task,
    cancel_task_fn = cancel_task
)]
/// MCP server exposing a task probe tool.
impl TaskProbeServer {
    /// Create a task probe server that logs to `log`.
    fn new(log: Option<&PathBuf>) -> Result<Self> {
        let log = log
            .map(|path| OpenOptions::new().create(true).append(true).open(path))
            .transpose()?
            .map(Mutex::new);
        Ok(Self {
            tasks: TaskStore::new().with_poll_interval(Duration::from_millis(250)),
            log,
        })
    }

    /// Append a JSONL event when logging is enabled.
    fn record(&self, event: &str, payload: &Value) -> Result<()> {
        let Some(log) = &self.log else {
            return Ok(());
        };
        let mut file = log
            .lock()
            .map_err(|_| Error::InternalError("the log lock is poisoned".to_owned()))?;
        serde_json::to_writer(&mut *file, &json!({ "event": event, "payload": payload }))?;
        writeln!(file)?;
        Ok(())
    }

    #[tool]
    /// Run a probe, as a task when the client accepts tasks.
    async fn task_probe(
        &self,
        context: &ServerCtx,
        params: ProbeParams,
    ) -> Result<CallToolResponse> {
        self.record(
            "tools/call",
            &json!({
                "token": params.token,
                "accepts_tasks": context.accepts_tasks(),
            }),
        )?;
        if !context.accepts_tasks() {
            return Ok(CallToolResponse::result(probe_result(&params.token)));
        }
        let task = self
            .tasks
            .spawn(context, move |task| run_probe(task, params))?;
        Ok(CallToolResponse::task(task))
    }

    /// Return the state of a task.
    async fn get_task(&self, context: &ServerCtx, task_id: String) -> Result<DetailedTask> {
        self.record("tasks/get", &json!({ "taskId": task_id }))?;
        self.tasks.get(context, &task_id)
    }

    /// Answer the input requests of a task.
    async fn update_task(
        &self,
        context: &ServerCtx,
        task_id: String,
        input_responses: InputResponses,
    ) -> Result<()> {
        self.record(
            "tasks/update",
            &json!({ "taskId": task_id, "inputResponses": input_responses }),
        )?;
        self.tasks.update(context, &task_id, input_responses)
    }

    /// Cancel a task.
    async fn cancel_task(&self, context: &ServerCtx, task_id: String) -> Result<()> {
        self.record("tasks/cancel", &json!({ "taskId": task_id }))?;
        self.tasks.cancel(context, &task_id)
    }
}

/// Run the work of one probe task.
async fn run_probe(task: TaskHandle, params: ProbeParams) -> Result<CallToolResult> {
    task.set_status_message("Probe task accepted");
    if params.confirm {
        let confirm = ElicitRequestParams::Form(ElicitRequestFormParams {
            mode: None,
            message: format!("Complete probe {}?", params.token),
            requested_schema: ElicitSchema {
                schema: None,
                schema_type: "object".to_owned(),
                properties: HashMap::new(),
                required: None,
            },
            _meta: None,
        });
        let mut requests = InputRequests::default();
        requests.insert("confirm", InputRequest::Elicit(Box::new(confirm)));
        let answers = task.ask(requests).await?;
        if answers.get::<Value>("confirm").is_none() {
            return Err(Error::InvalidParams(
                "the probe was not confirmed".to_owned(),
            ));
        }
    }
    Ok(probe_result(&params.token))
}

/// Return the final result of a probe.
fn probe_result(token: &str) -> CallToolResult {
    CallToolResult::new().with_text_content(format!("task-probe-ok:{token}"))
}

#[derive(Parser)]
#[command(name = "task_probe_server")]
#[command(about = "Stdio MCP server for probing support of the Tasks extension")]
/// CLI options for the task probe server.
struct Cli {
    /// Optional JSONL file recording task-related requests.
    #[arg(long)]
    log: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // Open the log once, so a bad path fails at start.
    TaskProbeServer::new(cli.log.as_ref())?;
    let versions = SupportedProtocolVersions::new([
        ProtocolVersion::V2026_07_28,
        ProtocolVersion::V2025_11_25,
    ])
    .map_err(|error| Error::InvalidConfiguration(error.to_string()))?;
    Server::new(move || TaskProbeServer::new(cli.log.as_ref()).expect("the log opened at start"))
        .with_protocol_versions(versions)
        .serve_stdio()
        .await
}
