//! A tool that its operator shows and hides while the server runs.
//!
//! A predicate of a `ToolSet` decides whether a tool is visible. It also sees
//! the request, through `ToolSetView::context`, so a server with authorization
//! can show other tools to other users. A call must not change the tool list,
//! so here the operator does it, on the console.
//!
//! Run with:
//!   cargo run --example progressive_visibility
//!   cargo run --example basic_client -- tcp --port 3001

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tmcp::{
    Arguments, Result, Server, ServerCtx, ToolFuture, ToolResult, ToolSet, Visibility, mcp_server,
    schema::{CallToolResult, ServerNotification, Tool, ToolSchema},
    tool_params,
};
use tokio::io::{AsyncBufReadExt, BufReader, stdin};

/// The arguments of the echo tool.
#[tool_params]
struct EchoParams {
    /// Message to echo back.
    message: String,
}

/// A server with one tool that is not always visible.
struct VisibilityServer {
    /// The tools of the server.
    tools: ToolSet,
}

/// Answer a call of the beta tool.
fn beta_greet<'a>(_ctx: &'a ServerCtx, _args: Option<Arguments>) -> ToolFuture<'a> {
    Box::pin(async { Ok(CallToolResult::new().with_text_content("hello from the beta tool")) })
}

#[mcp_server(toolset = tools)]
impl VisibilityServer {
    /// Create a server that shows the beta tool while `beta` holds.
    fn new(beta: Arc<AtomicBool>) -> Self {
        let tools = ToolSet::default();
        tools
            .register_with_visibility(
                "beta_greet",
                Tool::new("beta_greet", ToolSchema::default())
                    .with_description("Greet from a beta-only tool"),
                Visibility::When(Arc::new(move |_view| beta.load(Ordering::Relaxed))),
                beta_greet,
            )
            .expect("the name of the tool is valid and unique");
        Self { tools }
    }

    /// Echo back a message.
    #[tool(always)]
    async fn echo(&self, params: EchoParams) -> ToolResult<CallToolResult> {
        Ok(CallToolResult::new().with_text_content(params.message))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let beta = Arc::new(AtomicBool::new(false));
    let shared = Arc::clone(&beta);
    let server = Server::new(move || VisibilityServer::new(Arc::clone(&shared)));
    let listener = server.serve_tcp("127.0.0.1:3001").await?;
    println!("Listening on {}", listener.bound_addr);

    println!("Press Enter to show or hide the beta tool, and Ctrl+D to stop.");
    let mut lines = BufReader::new(stdin()).lines();
    while lines.next_line().await?.is_some() {
        let visible = !beta.fetch_xor(true, Ordering::Relaxed);
        // Tell the clients to read the list again.
        listener.send_server_notification(&ServerNotification::tool_list_changed());
        println!(
            "The beta tool is {}",
            if visible { "visible" } else { "hidden" }
        );
    }
    listener.stop().await
}
