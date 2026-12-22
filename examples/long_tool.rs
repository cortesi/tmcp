//! A slow tool that reports its progress and stops when the client cancels
//! it, and a client that sets a deadline.
//!
//! Both sides run in this process, over an in-memory stream.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tmcp::{
    Client, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx, ToolResult, mcp_server,
    schema::{CallToolResult, ServerNotification},
};
use tokio::{io, select, time::sleep};

/// A server with slow work.
struct Builder;

#[mcp_server]
impl Builder {
    /// Run a number of build steps.
    #[tool(flat)]
    async fn build(&self, ctx: &ServerCtx, steps: u32) -> ToolResult<CallToolResult> {
        for step in 1..=steps {
            // Nothing stops a handler from outside, so it watches for the end
            // of its request and of its connection.
            let stopped = async {
                select! {
                    () = ctx.cancelled() => {}
                    () = ctx.connection_closed() => {}
                }
            };
            select! {
                () = sleep(Duration::from_millis(100)) => {}
                () = stopped => {
                    println!("server: stopped in step {step}");
                    return Ok(CallToolResult::error("stopped"));
                }
            }
            let message = format!("step {step}");
            ctx.send_progress_update(Some(f64::from(steps)), Some(&message));
        }
        Ok(CallToolResult::new().with_text_content("built"))
    }
}

/// Prints the progress of the calls.
struct Printer;

#[async_trait]
impl ClientHandler for Printer {
    async fn notification(&self, _ctx: &ClientCtx, notification: ServerNotification) -> Result<()> {
        if let ServerNotification::Progress { message, .. } = notification {
            println!("client: {}", message.unwrap_or_default());
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let (server_stream, client_stream) = io::duplex(8 * 1024);
    let (reader, writer) = io::split(server_stream);
    let server = tokio::spawn(Server::new(|| Builder).serve_stream(reader, writer));

    let mut client = Client::new("long-tool", "0.1.0").with_handler(Printer);
    let (reader, writer) = io::split(client_stream);
    client.connect_stream(reader, writer).await?;

    let call = client
        .call_tool("build", json!({ "steps": 3 }))
        .with_progress_token("first");
    println!("client: {:?}", call.await?.text());

    // A call past its deadline is cancelled. So is a call whose future drops.
    let call = client
        .call_tool("build", json!({ "steps": 100 }))
        .with_timeout(Duration::from_millis(250));
    match call.await {
        Err(Error::Timeout { .. }) => println!("client: out of time"),
        other => println!("client: {other:?}"),
    }

    client.disconnect().await;
    server.await.expect("the server does not panic")
}
