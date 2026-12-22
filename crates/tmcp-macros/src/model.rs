//! Data model for the macro expansion pipeline.
//!
//! These types capture everything the macros learn while parsing an annotated
//! impl block or attribute argument list, and everything code generation needs
//! to emit the expansion.

use syn::parse::Parse;

use crate::{
    handler::{Callback, CallbackCap},
    parse::{parse_arguments, parse_ident_from_expr, parse_paths},
};

#[derive(Debug)]
/// Description of an impl method tagged as a tool.
pub struct ToolMethod {
    /// Method identifier for the tool.
    pub ident: syn::Ident,
    /// Tool name advertised to clients (identifier without any raw prefix).
    pub name: String,
    /// Collected doc comments for the tool.
    pub docs: String,
    /// Whether the tool expects a ServerCtx parameter.
    pub has_ctx: bool,
    /// Parameter type metadata for the tool method.
    pub params_kind: ParamsKind,
    /// Declared return type.
    pub return_ty: syn::Type,
    /// The `T` of a declared `ToolResult<T>`, which gives the output schema.
    pub output: Option<syn::Type>,
    /// Parsed tool attribute metadata.
    pub attrs: ToolAttrs,
}

#[derive(Debug)]
/// Description of a free function tagged as a delegated tool.
pub struct FreeToolInfo {
    /// Tool metadata shared with method tools.
    pub tool: ToolMethod,
    /// State type accepted by the function's first parameter.
    pub state_ty: syn::Type,
}

#[derive(Debug)]
/// Description of an impl method tagged as a group factory.
pub struct GroupMethod {
    /// Method identifier for constructing the group.
    pub ident: syn::Ident,
    /// Optional path segment in place of the name of the group.
    pub segment: Option<String>,
}

#[derive(Debug, Clone)]
/// A single flat parameter in a tool signature.
pub struct FlatParam {
    /// Identifier for the parameter.
    pub ident: syn::Ident,
    /// Type of the parameter.
    pub ty: syn::Type,
    /// Attributes to attach to the generated struct field.
    pub attrs: Vec<syn::Attribute>,
}

#[derive(Debug, Clone)]
/// Parameter shape for a tool method.
pub enum ParamsKind {
    /// Tool takes no parameters.
    None,
    /// Tool takes unit parameters (`()`).
    Unit,
    /// Tool takes a typed parameter struct.
    Typed(Box<syn::Type>),
    /// Tool takes flat parameters expanded from the signature.
    Flat(Vec<FlatParam>),
}

#[derive(Debug, Default, Clone)]
/// Metadata parsed from a #[tool(...)] attribute.
pub struct ToolAttrs {
    /// Optional display title for the tool.
    pub title: Option<String>,
    /// Whether the tool should be treated as read-only.
    pub read_only: Option<bool>,
    /// Whether the tool is destructive.
    pub destructive: Option<bool>,
    /// Whether the tool is idempotent.
    pub idempotent: Option<bool>,
    /// Whether the tool can access open-world resources.
    pub open_world: Option<bool>,
    /// Optional output schema override.
    pub output_schema: Option<syn::Type>,
    /// Optional expression that supplies the description in place of the doc
    /// comment.
    pub description: Option<syn::Expr>,
    /// Optional expression that supplies the input schema in place of the
    /// schema of the parameter type.
    pub input_schema: Option<syn::Expr>,
    /// Icon URLs for the tool.
    pub icons: Vec<String>,
    /// Whether to apply default argument handling.
    pub defaults: bool,
    /// Whether to force flat handling for single-argument tools.
    pub flat: bool,
    /// Whether the tool should always be visible when using ToolSet.
    pub always: bool,
}

#[derive(Debug, Default)]
/// Metadata parsed from a #[group(...)] attribute.
pub struct GroupMeta {
    /// Optional group name override.
    pub name: Option<String>,
    /// Optional description override.
    pub description: Option<String>,
    /// Optional deactivator visibility override.
    pub show_deactivator: Option<bool>,
    /// Optional activation hook method name.
    pub on_activate: Option<syn::Ident>,
    /// Optional deactivation hook method name.
    pub on_deactivate: Option<syn::Ident>,
}

#[derive(Debug)]
/// Summary of the server impl block and its tool methods.
pub struct ServerInfo {
    /// Self type of the annotated impl block.
    pub self_ty: syn::Type,
    /// Generics declared on the annotated impl block.
    pub generics: syn::Generics,
    /// Identifier of the server type (last path segment, without any raw
    /// prefix).
    pub struct_name: String,
    /// Doc comment used as the server description.
    pub description: String,
    /// Tool methods discovered in the impl block.
    pub tools: Vec<ToolMethod>,
    /// Group factory methods discovered in the impl block.
    pub groups: Vec<GroupMethod>,
}

/// One raw argument that resolves delegated tool state.
#[derive(Debug)]
pub struct ToolStateParam {
    /// Argument name inserted into each delegated tool schema.
    pub name: syn::Ident,
    /// Argument type used to generate the property schema.
    pub ty: syn::Type,
    /// Argument description inserted into the property schema.
    pub description: syn::LitStr,
}

impl Parse for ToolStateParam {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let content;
        syn::parenthesized!(content in input);
        let name = content.parse()?;
        content.parse::<syn::Token![:]>()?;
        let ty = content.parse()?;
        content.parse::<syn::Token![,]>()?;
        let description = content.parse()?;
        if !content.is_empty() {
            return Err(content.error("unexpected tool_state_param content"));
        }
        Ok(Self {
            name,
            ty,
            description,
        })
    }
}

#[derive(Debug, Default)]
/// Parsed macro arguments for #[mcp_server].
pub struct ServerMacroArgs {
    /// Configured `*_fn` callbacks in declaration order.
    pub callbacks: Vec<Callback>,
    /// Optional server name override.
    pub name: Option<syn::Expr>,
    /// Optional server version override.
    pub version: Option<syn::Expr>,
    /// Optional instructions override.
    pub instructions: Option<syn::Expr>,
    /// Optional ToolSet field name for progressive discovery.
    pub toolset: Option<syn::Ident>,
    /// Optional `TaskStore` of the server.
    pub tasks: Option<syn::Expr>,
    /// Free tool functions delegated to by the server.
    pub tools: Vec<syn::Path>,
    /// Generated delegated-tool groups mounted by the server.
    pub tool_groups: Vec<syn::Path>,
    /// Callback that resolves state for delegated tools.
    pub tool_state_fn: Option<syn::Ident>,
    /// Raw argument required to resolve delegated tool state.
    pub tool_state_param: Option<ToolStateParam>,
}

impl Parse for ServerMacroArgs {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut args = Self::default();
        parse_arguments(input, |name| {
            match name.to_string().as_str() {
                _ if Callback::is_argument(name) => {
                    args.callbacks.push(Callback::new(name, input.parse()?));
                }
                "name" => args.name = Some(input.parse()?),
                "version" => args.version = Some(input.parse()?),
                "instructions" => args.instructions = Some(input.parse()?),
                "toolset" => args.toolset = Some(parse_ident_from_expr(&input.parse()?)?),
                "tasks" => args.tasks = Some(input.parse()?),
                "tools" => args.tools = parse_paths(name, input)?,
                "tool_groups" => args.tool_groups = parse_paths(name, input)?,
                "tool_state_fn" => args.tool_state_fn = Some(input.parse()?),
                "tool_state_param" => args.tool_state_param = Some(input.parse()?),
                _ => return Ok(false),
            }
            Ok(true)
        })?;
        Ok(args)
    }
}

impl ServerMacroArgs {
    /// Return whether a callback implies the capability `cap`.
    pub fn has_cap(&self, cap: CallbackCap) -> bool {
        self.callbacks.iter().any(|callback| callback.cap == cap)
    }

    /// Return whether the resource callbacks imply list-change
    /// notifications, or `None` without resource callbacks.
    pub fn resources(&self) -> Option<bool> {
        let lists = self.has_cap(CallbackCap::Resources { list_changed: true });
        let reads = self.has_cap(CallbackCap::Resources {
            list_changed: false,
        });
        (lists || reads).then_some(lists)
    }
}
