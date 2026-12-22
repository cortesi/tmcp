//! The macros of `tmcp`, which re-exports them.
//!
//! `#[mcp_server]` on an impl block implements `ServerHandler` for the type.
//! It finds the methods with `#[tool]`, and writes `list_tools`, `call_tool`,
//! and `describe` from them. By default:
//! - The name of the server is the name of the type in snake case: `MyServer`
//!   becomes `my_server`.
//! - The version is the `CARGO_PKG_VERSION` of the crate that uses the macro.
//! - The instructions are the doc comment of the impl block. Clients can give
//!   them to their model, so write them for the model.
//!
//! The macro accepts these arguments:
//! - `describe_fn`: Use this method instead of the generated `describe`
//! - `name`, `version`, `instructions`: Override the defaults above
//! - `toolset`: Use a ToolSet field for progressive discovery
//! - `tools`: Delegate a static list of tools to annotated free functions
//! - `tool_groups`: Delegate generated groups of annotated free functions
//! - `tool_state_fn`: Resolve state for the delegated free functions
//! - `tool_state_param`: Add one raw state-selector argument to delegated tool
//!   schemas
//! - `resources_fn`: Forward `resources/list` to an async method
//! - `read_resource_fn`: Forward `resources/read` to an async method
//! - `resource_templates_fn`: Forward `resources/templates/list` to an async
//!   method
//! - `connect_fn`: Forward `on_connect`, without the remote address, to an
//!   async method
//! - `shutdown_fn`: Forward `on_shutdown` to an async method
//! - `tasks`: Serve the Tasks extension from a `TaskStore`: the name of a field
//!   of the server, or an expression such as `self.state.tasks`
//!
//! All tool methods must be async and have one of the following signatures:
//!
//! ```ignore
//! async fn tool_name(&self, context: &ServerCtx, params: ToolParams) -> Result<schema::CallToolResult>
//! async fn task_tool(&self, context: &ServerCtx, params: ToolParams) -> Result<schema::Task>
//! async fn maybe_task_tool(&self, context: &ServerCtx, params: ToolParams) -> ToolResult<schema::CallToolResponse>
//! async fn tool_name(&self, context: &ServerCtx, params: ToolParams) -> ToolResult<T>
//! async fn tool_name(&self, context: &ServerCtx) -> ToolResult<T>
//! async fn tool_name(&self, params: ToolParams) -> ToolResult<T>
//! async fn tool_name(&self) -> ToolResult<T>
//! async fn tool_name(&self, context: &ServerCtx, a: Type1, b: Type2) -> ToolResult<T>
//! async fn tool_name(&self, a: Type1, b: Type2) -> ToolResult<T>
//! async fn delegated(state: &State, context: &ServerCtx, params: ToolParams) -> ToolResult<T>
//! ```
//!
//! The `context: &ServerCtx` parameter is optional. Tools may also omit
//! parameters or accept `()` for parameter-less tools.
//! Single-argument tools still default to struct-style parameters; use
//! `#[tool(flat)]` to force flat argument handling for one-argument tools.
//! A call without arguments is a call with an empty object.
//!
//! A tool answers with a task by returning `Task`, or
//! `CallToolResponse::Task`, and only when `ServerCtx::accepts_tasks` holds;
//! `tmcp::TaskStore::spawn` makes the task. A server that keeps its tasks in a
//! store of its own wraps the generated handler: a `ServerHandler` impl with
//! `#[delegate_server_handler]` adds the task methods.
//!
//! `ToolResult<T>` is `Result<T, ToolError>`, and the model sees a `ToolError`
//! as a failed call. `?` converts a `tmcp::Error` too, so a tool can use
//! `ctx.elicit(...).await?`. An error with a protocol meaning, such as a
//! request for client input, then answers the call as the protocol defines. A
//! tool that builds an `InputRequiredResult` returns it with
//! `Err(result.into())`.
//!
//! A delegated function uses the same optional context, parameter, and return
//! shapes. Its first parameter is a shared state reference. The server
//! resolver receives unchanged `Option<&Arguments>` before typed decoding and
//! returns `ToolResult<State>`. `tool_state_param = (name: Type,
//! "Description.")` adds one required argument to each delegated tool schema.
//!
//! The parameter struct (`ToolParams` in this example) must implement
//! `schemars::JsonSchema` and `serde::Deserialize`. `#[tool_params]` derives
//! both.
//!
//! `#[mcp(header = "Name")]` on a field of a `#[tool_params]` struct, or on a
//! flat parameter, sends the argument as an `Mcp-Param-Name` header too, in
//! modern requests over HTTP. A proxy can then route a call without its body.
//! The parameter must be a string, an integer, or a boolean.
//!
//! The callback methods must use these signatures:
//!
//! ```ignore
//! async fn resources(
//!     &self,
//!     context: &ServerCtx,
//!     cursor: Option<schema::Cursor>,
//! ) -> Result<schema::ListResourcesResult>
//!
//! async fn read_resource(
//!     &self,
//!     context: &ServerCtx,
//!     uri: String,
//! ) -> Result<schema::ReadResourceResult>
//!
//! async fn resource_templates(
//!     &self,
//!     context: &ServerCtx,
//!     cursor: Option<schema::Cursor>,
//! ) -> Result<schema::ListResourceTemplatesResult>
//!
//! async fn connect(&self, context: &ServerCtx) -> Result<()>
//!
//! async fn shutdown(&self) -> Result<()>
//! ```
//!
//! The doc comment of a tool is its description. `#[tool]` accepts these
//! arguments:
//! - `read_only`, `destructive`, `idempotent`, `open_world` (or `read_only =
//!   true/false`, etc.)
//! - `title = "..."` (tool display title)
//! - `output_schema = TypeName` (explicit output schema)
//! - `description = expr` (a description from an expression, in place of the
//!   doc comment)
//! - `input_schema = expr` (an input schema from an expression that converts
//!   into `ToolSchema`, such as a `serde_json::Value`; the parameter type still
//!   parses the arguments)
//! - `icon = "https://..."` or `icons("a", "b")`
//! - `flat` (force flat handling for single-argument tools)
//! - `always` (always visible when using ToolSet-backed servers)
//!
//! Example usage:
//!
//! ```ignore
//! use tmcp::{ToolResult, mcp_server, schema, tool, tool_params};
//!
//! #[tool_params]
//! struct EchoParams {
//!     /// The message to echo back.
//!     message: String,
//! }
//!
//! struct Basic;
//!
//! #[mcp_server]
//! /// Use `echo` to test the connection.
//! impl Basic {
//!     /// Return the message.
//!     #[tool]
//!     async fn echo(&self, params: EchoParams) -> ToolResult {
//!         Ok(schema::CallToolResult::new().with_text_content(params.message))
//!     }
//! }
//! ```
//!
//! Example with custom describe function:
//!
//! ```ignore
//! #[mcp_server(describe_fn = my_describe)]
//! impl MyServer {
//!     async fn my_describe(&self, context: &ServerCtx) -> Result<schema::ServerDescription> {
//!         Ok(schema::ServerDescription::new("my_custom_server")
//!             .with_version("2.0.0")
//!             .with_tools()
//!             .with_instructions("Call `status` first."))
//!     }
//! }
//! ```
//!
//! # Progressive discovery with ToolSet and groups
//!
//! Servers that expose many tools can register them in a `tmcp::ToolSet` field
//! and reveal them progressively. Pass the field name via `toolset`:
//!
//! ```ignore
//! #[derive(Default)]
//! struct Workbench {
//!     tools: tmcp::ToolSet,
//! }
//!
//! #[mcp_server(toolset = tools)]
//! impl Workbench {
//!     /// Tools marked `always` stay visible; others appear when their group activates.
//!     #[tool(always)]
//!     async fn status(&self) -> ToolResult<Status> { /* ... */ }
//!
//!     /// Factory methods marked #[group] register a child group of tools.
//!     #[group]
//!     fn math(&self) -> MathGroup {
//!         MathGroup::default()
//!     }
//! }
//! ```
//!
//! A group is a struct that derives `Group` and carries its tools in a
//! `#[group]` impl block. The group name defaults to the snake_case struct name
//! and the description to the struct's doc comment. The `#[group(...)]`
//! attribute on the struct overrides them with `name` and `description`, sets
//! hooks with `on_activate` and `on_deactivate`, and can hide the
//! `deactivate` tool of the group with `show_deactivator = false`:
//!
//! ```ignore
//! /// Arithmetic helpers.
//! #[derive(Clone, Default, Group)]
//! #[group(name = "math", on_activate = setup)]
//! struct MathGroup;
//!
//! #[group]
//! impl MathGroup {
//!     async fn setup(&self) -> Result<()> { Ok(()) }
//!
//!     #[tool]
//!     async fn add(&self, a: f64, b: f64) -> ToolResult<Sum> { /* ... */ }
//! }
//! ```
//!
//! On a `#[group]` factory method, the attribute accepts only `name = "..."` to
//! override the path segment for that edge. Group tools are addressed as
//! `group.tool` (nested groups as `parent.child.tool`).

#![warn(missing_docs)]

use proc_macro2::TokenStream;
use quote::quote;

/// Code generation for servers, toolsets, and groups.
mod codegen;
/// Derive expansion for tool response types and derive-merging attributes.
mod derives;
/// The `ServerHandler` methods and the macros that forward them.
mod handler;
/// Data model shared between parsing, validation, and code generation.
mod model;
/// Parsing of annotated impl blocks, attributes, and tool signatures.
mod parse;
/// Field-injection macros used internally by tmcp's schema module.
mod schema_ext;

/// Return an expansion, or its error as a compile error.
fn finish(expansion: syn::Result<TokenStream>) -> proc_macro::TokenStream {
    expansion
        .unwrap_or_else(|error| error.to_compile_error())
        .into()
}

/// Return an expansion, or its error next to the item, so that the item's
/// other uses do not fail as well.
fn finish_item(expansion: syn::Result<TokenStream>, item: &TokenStream) -> proc_macro::TokenStream {
    finish(expansion.or_else(|error| {
        let error = error.to_compile_error();
        Ok(quote! { #error #item })
    }))
}

/// Implement `ServerHandler` for a type from an impl block with `#[tool]`
/// methods. The crate documentation lists the arguments.
#[proc_macro_attribute]
pub fn mcp_server(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    finish(codegen::server::expand_mcp_server(
        attr.into(),
        &input.into(),
    ))
}

/// Delegate each omitted `ServerHandler` method to one inner handler.
///
/// `handle_request` is not delegated: its default calls the other methods, so
/// that a method of the impl takes effect.
#[proc_macro_attribute]
pub fn delegate_server_handler(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    finish(handler::expand_delegate(attr.into(), input.into()))
}

/// Mark a server method or delegated free function as an MCP tool.
#[proc_macro_attribute]
pub fn tool(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let input = input.into();
    finish_item(
        codegen::tool::expand_free_tool(&attr.into(), &input),
        &input,
    )
}

/// Generate a static group of delegated free tools.
///
/// The `state` type must match the shared state returned by the enclosing
/// server's `tool_state_fn`. Every path in `tools` must name a free function
/// annotated with [`tool`].
#[proc_macro_attribute]
pub fn tool_group(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    finish(codegen::tool_group::expand_tool_group(
        attr.into(),
        input.into(),
    ))
}

/// Mark a group impl block or group factory method.
///
/// Apply `#[group]` to a group impl block to generate ToolSet registration
/// and dispatch glue. Use `#[group]` on methods that return child groups.
/// When applied to a struct alongside `#[derive(Group)]`, the attribute
/// supplies group metadata.
#[proc_macro_attribute]
pub fn group(
    attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let input = input.into();
    finish_item(
        codegen::group::expand_group_attribute(&attr.into(), &input),
        &input,
    )
}

/// Derive `Deserialize` and `JsonSchema` for the parameters of a tool.
///
/// `#[mcp(header = "Name")]` on a field sends it as an HTTP header too.
#[proc_macro_attribute]
pub fn tool_params(
    _attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let item = syn::parse_macro_input!(input as syn::DeriveInput);
    derives::expand_tool_params(item).into()
}

/// Derive `Serialize`, `JsonSchema`, and `ToolResponse` for the structured
/// result of a tool.
#[proc_macro_attribute]
pub fn tool_result(
    _attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let item = syn::parse_macro_input!(input as syn::DeriveInput);
    derives::expand_tool_result(item).into()
}

/// Derive `ToolResponse` by encoding the type as structured content.
#[proc_macro_derive(ToolResponse)]
pub fn derive_tool_response(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    derives::expand_derive_tool_response(&input).into()
}

/// Derive `Group` for ToolSet-backed tool groups.
#[proc_macro_derive(Group, attributes(tmcp_group_meta, group))]
pub fn derive_group(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    finish(codegen::group::expand_derive_group(&input))
}

/// Adds the MCP `_meta` field to a struct with proper serde attributes and
/// builder methods.
///
/// Internal use only: this macro expands inside the tmcp crate's schema module
/// and is not part of the public macro API.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn with_meta(
    _attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let item = syn::parse_macro_input!(input as syn::DeriveInput);
    schema_ext::expand_meta(item, false).into()
}

/// Adds MCP `_meta` plus flattened extension fields for protocol objects that
/// inherit MCP `Result` or are otherwise open in the TypeScript schema.
///
/// Internal use only: this macro expands inside the tmcp crate's schema module
/// and is not part of the public macro API.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn with_open_meta(
    _attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let item = syn::parse_macro_input!(input as syn::DeriveInput);
    schema_ext::expand_meta(item, true).into()
}

/// Adds name and title fields to a struct with proper serde attributes,
/// documentation, and builder methods.
///
/// Internal use only: this macro expands inside the tmcp crate's schema module
/// and is not part of the public macro API.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn with_basename(
    _attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let item = syn::parse_macro_input!(input as syn::DeriveInput);
    schema_ext::expand_basename(item).into()
}
