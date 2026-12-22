//! A tool that asks the user for input, and a client that answers.
//!
//! Both sides run in this process, over an in-memory stream. The code is the
//! same for every protocol version. See `docs/protocol-eras.md`.

use std::collections::HashMap;

use async_trait::async_trait;
use tmcp::{
    Client, ClientCtx, ClientHandler, Result, Server, ServerCtx, ToolResult, mcp_server,
    schema::{
        CallToolResult, ClientCapabilities, ElicitRequestParams, ElicitResult, ElicitSchema,
        ElicitValue, StringSchema,
    },
};
use tokio::io;

/// A server that needs the name of the user.
struct Greeter;

#[mcp_server]
impl Greeter {
    // snips-start: server
    /// Greet the user by name.
    #[tool]
    async fn greet(&self, ctx: &ServerCtx) -> ToolResult<CallToolResult> {
        let form = ElicitSchema::new().with_required("name", StringSchema::new());
        let answer = ctx
            .elicit(ElicitRequestParams::form("What is your name?", form))
            .await?;
        // The content is absent when the user declines.
        let content = answer.content.unwrap_or_default();
        let greeting = match content.get("name") {
            Some(ElicitValue::String(name)) => format!("Hello, {name}!"),
            _ => "Hello, whoever you are!".to_owned(),
        };
        Ok(CallToolResult::new().with_text_content(greeting))
    }
    // snips-end: server
}

// snips-start: client
/// Answers the server in place of a user.
struct Answers(HashMap<String, ElicitValue>);

#[async_trait]
impl ClientHandler for Answers {
    async fn elicit(&self, _ctx: &ClientCtx, params: ElicitRequestParams) -> Result<ElicitResult> {
        match params {
            ElicitRequestParams::Form(_) => Ok(ElicitResult::accept(self.0.clone())),
            _ => Ok(ElicitResult::decline()),
        }
    }
}
// snips-end: client

#[tokio::main]
async fn main() -> Result<()> {
    let (server_stream, client_stream) = io::duplex(8 * 1024);
    let (reader, writer) = io::split(server_stream);
    let server = tokio::spawn(Server::new(|| Greeter).serve_stream(reader, writer));

    let answers = HashMap::from([("name".to_owned(), "Ada".into())]);
    let mut client = Client::new("client-input", "0.1.0")
        .with_capabilities(ClientCapabilities::default().with_elicitation())
        .with_handler(Answers(answers));
    let (reader, writer) = io::split(client_stream);
    client.connect_stream(reader, writer).await?;

    let result = client.call_tool("greet", ()).await?;
    println!("{}", result.text().unwrap_or_default());

    client.disconnect().await;
    server.await.expect("the server does not panic")
}
