//! # tmcp
//!
//! Clients and servers for the Model Context Protocol (MCP), on Tokio. They
//! speak the versions 2026-07-28, 2025-11-25, and 2025-06-18:
//! [`schema::SupportedProtocolVersions`] selects from these.
//!
//! # Servers
//!
//! A server is a type that implements [`ServerHandler`]. The [`mcp_server`]
//! macro writes this implementation from the methods with `#[tool]`:
//!
//! ```ignore
//! use tmcp::{Result, Server, ToolResult, mcp_server, schema::CallToolResult, tool, tool_params};
//!
//! struct Greeter;
//!
//! #[tool_params]
//! struct GreetParams {
//!     /// The name of the person.
//!     name: String,
//! }
//!
//! #[mcp_server]
//! /// Greets people by name.
//! impl Greeter {
//!     /// Greet a person.
//!     #[tool]
//!     async fn greet(&self, params: GreetParams) -> ToolResult {
//!         Ok(CallToolResult::new().with_text_content(format!("Hello, {}!", params.name)))
//!     }
//! }
//!
//! #[tokio::main]
//! async fn main() -> Result<()> {
//!     Server::new(|| Greeter).serve_stdio().await
//! }
//! ```
//!
//! The arguments of the macro forward resources and other parts of the protocol
//! to methods of the server. Implement [`ServerHandler`] by hand for the parts
//! that the macro does not cover, such as prompts.
//! [`delegate_server_handler`] combines the two: an implementation by hand
//! forwards the methods that it leaves out to an inner handler.
//!
//! # Clients
//!
//! [`Client`] connects to a server and calls it. Each connect method
//! initializes the connection, except those whose name ends in `raw` and
//! [`Client::connect`]. A [`ClientHandler`] answers the server when it asks for
//! input.
//!
//! # Transports
//!
//! | Transport | Server | Client |
//! | --- | --- | --- |
//! | Standard input and output | [`Server::serve_stdio`] | [`Client::connect_process`], [`Client::connect_stdio`] |
//! | TCP | [`Server::serve_tcp`] | [`Client::connect_tcp`] |
//! | Unix socket | `Server::serve_unix` | `Client::connect_unix` |
//! | Any byte stream | [`Server::serve_stream`] | [`Client::connect_stream`] |
//! | HTTP, with OAuth | The `tmcp-http` crate | The `tmcp-http` crate |
//!
//! # Crates
//!
//! `tmcp-core` holds the protocol types: [`schema`], [`Arguments`], [`Error`],
//! and the [`McpApi`] snapshots. It has no runtime, and compiles for
//! `wasm32-unknown-unknown`. `tmcp-macros` holds the macros. This crate
//! re-exports both. No crate has Cargo features.

#![warn(missing_docs)]

#[doc(hidden)]
pub mod __private;
/// Client implementation and transport orchestration.
#[allow(
    clippy::multiple_inherent_impl,
    reason = "each module of the client holds the methods of one concern"
)]
mod client;
/// JSON-RPC codec for stream framing.
mod codec;
/// Connection traits for clients and servers.
mod connection;
/// Client/server context types.
mod context;
/// Custom requests between a server and its client.
mod custom;
/// Era routing of server connections.
mod era;
/// JSON-RPC message definitions.
mod jsonrpc;
pub mod legacy;
/// Inspection of MCP APIs from server handlers and connected clients.
mod mcp_api_inspect;
/// Request/response routing and tracking.
mod request_handler;
/// Server implementation and handle types.
mod server;
/// The in-memory store of the Tasks extension.
mod tasks;
pub mod testutils;
/// Tool registration and progressive discovery support.
mod toolset;
/// Transport traits and adapters.
pub mod transport;

pub use client::{Client, SpawnedServer, Subscription, ToolCall};
pub use connection::{ClientHandler, ServerHandler};
pub use context::{ClientCtx, ServerCtx};
pub use custom::{CUSTOM_PAYLOAD_LIMIT, CustomRequest};
pub use era::RequestContext;
pub use mcp_api_inspect::{inspect_client, inspect_server};
pub use request_handler::PendingRequest;
pub use server::{
    RequestPrincipal, Server, ServerHandle,
    dispatch::{handle_custom_request, handle_request},
    listener::ListenerHandle,
};
pub use tasks::{TaskHandle, TaskStore};
pub use tmcp_core::{
    Arguments, AuthChallenge, Error, McpApi, McpApiRefreshSnapshot, McpApiRefreshState,
    McpApiRenderOptions, Result, ToolError, ToolResponse, ToolResult, render_mcp_api, schema,
};
pub use tmcp_macros::{
    Group, ToolResponse, delegate_server_handler, group, mcp_server, tool, tool_group, tool_params,
    tool_result,
};
pub use toolset::{
    ActivationHook, Group, GroupConfig, GroupInfo, ToolFuture, ToolSet, ToolSetView, Visibility,
};

/// Static schema and dispatch contract for a generated delegated-tool group.
pub trait ToolGroup {
    /// Shared state resolved by the enclosing server for each tool call.
    type State: Send + Sync + 'static;

    /// Exact tool names owned by this group.
    const NAMES: &'static [&'static str];

    /// Builds the MCP schemas for this group's tools.
    fn schemas() -> Vec<schema::Tool>;

    /// Dispatches one group-owned tool call.
    fn call<'a>(
        state: Self::State,
        context: &'a ServerCtx,
        name: &str,
        arguments: Option<Arguments>,
    ) -> __private::ToolCallFuture<'a>;
}
