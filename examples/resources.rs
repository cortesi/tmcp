//! A server with a resource that changes, and a client that follows it.
//!
//! Both sides run in this process, over an in-memory stream.

use std::sync::{Mutex, PoisonError};

use tmcp::{
    Client, Error, Result, Server, ServerCtx, ToolResult, mcp_server,
    schema::{
        CallToolResult, Cursor, ListResourcesResult, ReadResourceResult, Resource,
        ServerDescription, ServerNotification, SubscriptionFilter,
    },
};
use tokio::io;

/// The URI of the resource.
const NOTE: &str = "note://today";

// snips-start: server
/// A server with one note.
#[derive(Default)]
struct Notes {
    /// The text of the note.
    text: Mutex<String>,
}

#[mcp_server(
    describe_fn = describe,
    resources_fn = list_resources,
    read_resource_fn = read_resource
)]
impl Notes {
    /// Declare the tool, and a resource that clients can subscribe to.
    async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
        Ok(ServerDescription::new("notes")
            .with_tools()
            .with_resources_subscribe())
    }

    /// List the note.
    async fn list_resources(
        &self,
        _ctx: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListResourcesResult> {
        Ok(ListResourcesResult::new().with_resource(Resource::new("Today", NOTE)))
    }

    /// Return the text of the note.
    async fn read_resource(&self, _ctx: &ServerCtx, uri: String) -> Result<ReadResourceResult> {
        if uri != NOTE {
            return Err(Error::ResourceNotFound { uri });
        }
        let text = self.text.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(ReadResourceResult::new().with_text(uri, text.clone()))
    }

    /// Replace the text of the note.
    #[tool(flat)]
    async fn write(&self, ctx: &ServerCtx, text: String) -> ToolResult<CallToolResult> {
        *self.text.lock().unwrap_or_else(PoisonError::into_inner) = text;
        // This reaches the clients that follow the note.
        ctx.notify(ServerNotification::resource_updated(NOTE))?;
        Ok(CallToolResult::new().with_text_content("written"))
    }
}
// snips-end: server

#[tokio::main]
async fn main() -> Result<()> {
    let (server_stream, client_stream) = io::duplex(8 * 1024);
    let (reader, writer) = io::split(server_stream);
    let server = tokio::spawn(Server::new(Notes::default).serve_stream(reader, writer));

    let mut client = Client::new("notes-client", "0.1.0");
    let (reader, writer) = io::split(client_stream);
    client.connect_stream(reader, writer).await?;

    // snips-start: client
    let filter = SubscriptionFilter::default().with_resource(NOTE);
    let mut changes = client.listen(filter).await?;
    client
        .call_tool("write", serde_json::json!({ "text": "Buy milk" }))
        .await?;
    // `None` ends a subscription that the server closed.
    if let Some(change) = changes.next().await {
        println!("{:?}", change?);
        println!("{:?}", client.read_resource(NOTE).await?.contents);
    }
    // snips-end: client

    drop(changes);
    client.disconnect().await;
    server.await.expect("the server does not panic")
}
