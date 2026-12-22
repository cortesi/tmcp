//! MCP protocol schema types.
//!
//! This module contains the data structures defined by the Model Context
//! Protocol (MCP) specification. These types represent the protocol's message
//! formats, capabilities, and data payloads.
//!
//! For detailed semantics of each type, refer to the
//! [MCP specification](https://spec.modelcontextprotocol.io/).

/// JSON-RPC 2.0 message types and constants for the MCP protocol.
mod jsonrpc;
/// Request and notification types for client-server communication.
mod requests;

/// Capability types and helpers.
mod capabilities;
/// Completion request/response types.
mod completions;
/// Content payload types.
mod content;
/// Server discovery, cache hints, and the era-neutral server description.
mod discovery;
/// Elicitation types and the schema of a form.
mod elicitation;
/// The two protocol eras and the wire projection for each.
mod era;
/// Icon metadata types.
mod icons;
/// Implementation metadata.
mod implementation;
/// Types, methods, and projections of the legacy era only.
pub mod legacy;
/// Logging types.
mod logging;
/// Multi round-trip request types.
mod mrtr;
/// Prompt types.
mod prompts;
/// Resource types and helpers.
mod resources;
/// Root listing types.
mod roots;
/// Sampling types.
mod sampling;
/// Subscription types.
mod subscriptions;
/// Task types and helpers.
mod tasks;
/// Tool parameters mirrored into HTTP headers.
mod tool_headers;
/// Tool results and responses.
mod tool_result;
/// Tool schemas and their validation.
mod tool_schema;
/// Tool definitions.
mod tools;

pub use capabilities::*;
pub use completions::*;
pub use content::*;
pub use discovery::*;
pub use elicitation::*;
pub use era::*;
pub use icons::*;
pub use implementation::*;
pub use jsonrpc::*;
pub use logging::*;
pub use mrtr::*;
pub use prompts::*;
pub use requests::*;
pub use resources::*;
pub use roots::*;
pub use sampling::*;
pub use subscriptions::*;
pub use tasks::*;
pub use tool_headers::*;
pub use tool_result::*;
pub use tool_schema::*;
pub use tools::*;
