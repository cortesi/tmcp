//! Stdio MCP server for probing support of the Tasks extension.
//!
//! The server is small and deterministic, so that an MCP host can be checked
//! for the whole task flow: a `tools/call` answered with a task handle, then
//! `tasks/get` polls, an `input_required` round through `tasks/update`, and
//! `tasks/cancel`. A client that does not declare the extension, or a legacy
//! connection, gets the result at once instead. The log names the method of
//! each request that the host sends.
//!
//! Run with:
//!   cargo run --example task_probe_server -- --log /tmp/task-probe.log

use std::{fs::OpenOptions, path::PathBuf, sync::Mutex, time::Duration};

use clap::Parser;
use tmcp::{
    Result, Server, ServerCtx, TaskHandle, TaskStore, mcp_server,
    schema::{CallToolResponse, CallToolResult, ElicitAction, ElicitRequestParams, ElicitSchema},
    tool_params,
};
use tracing::info;
use tracing_subscriber::fmt;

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
}

#[mcp_server(name = "task_probe_server", tasks = tasks)]
/// MCP server exposing a task probe tool.
impl TaskProbeServer {
    #[tool]
    /// Run a probe, as a task when the client accepts tasks.
    async fn task_probe(
        &self,
        context: &ServerCtx,
        params: ProbeParams,
    ) -> Result<CallToolResponse> {
        if !context.accepts_tasks() {
            info!("the client accepts no task");
            return Ok(probe_result(&params.token).into());
        }
        let task = self
            .tasks
            .spawn(context, move |task| run_probe(task, params))?;
        Ok(task.into())
    }
}

/// Run the work of one probe task.
async fn run_probe(task: TaskHandle, params: ProbeParams) -> Result<CallToolResult> {
    task.set_status_message("Probe task accepted");
    if params.confirm {
        let question = format!("Complete probe {}?", params.token);
        let answer = task
            .elicit(ElicitRequestParams::form(question, ElicitSchema::new()))
            .await?;
        info!("the user answered with {:?}", answer.action);
        if answer.action != ElicitAction::Accept {
            return Ok(CallToolResult::error(
                "DECLINED",
                "the user did not confirm the probe",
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
    /// Optional log file, which records each request.
    #[arg(long)]
    log: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    if let Some(path) = Cli::parse().log {
        let log = OpenOptions::new().create(true).append(true).open(path)?;
        fmt().with_writer(Mutex::new(log)).with_ansi(false).init();
    }
    Server::new(|| TaskProbeServer {
        tasks: TaskStore::new().with_poll_interval(Duration::from_millis(250)),
    })
    .serve_stdio()
    .await
}
