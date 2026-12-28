//! Parsing of annotated impl blocks, attributes, and tool signatures.

use std::collections::HashSet;

use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Expr, ExprLit, ImplItem, ItemImpl, Lit, Meta, Result, ext::IdentExt, punctuated::Punctuated,
    spanned::Spanned,
};

use crate::model::{
    FlatParam, FreeToolInfo, GroupMeta, GroupMethod, ParamsKind, ServerInfo, ToolAttrs, ToolMethod,
};

/// The most characters in a tool name.
const MAX_TOOL_NAME: usize = 128;

/// Parse comma-separated `name = value` macro arguments, each at most once.
///
/// `value` reads the value of the argument that it is given, and returns
/// `false` for a name that it does not know.
pub fn parse_arguments(
    input: syn::parse::ParseStream,
    mut value: impl FnMut(&syn::Ident) -> Result<bool>,
) -> Result<()> {
    let mut seen = HashSet::new();
    while !input.is_empty() {
        let name: syn::Ident = input.parse()?;
        if !seen.insert(name.to_string()) {
            return Err(syn::Error::new(
                name.span(),
                format!("duplicate argument: {name}"),
            ));
        }
        input.parse::<syn::Token![=]>()?;
        if !value(&name)? {
            return Err(syn::Error::new(
                name.span(),
                format!("Unknown argument: {name}"),
            ));
        }
        if !input.is_empty() {
            input.parse::<syn::Token![,]>()?;
        }
    }
    Ok(())
}

/// Parse the value of the argument `name`: a non-empty array of paths.
pub fn parse_paths(name: &syn::Ident, input: syn::parse::ParseStream) -> Result<Vec<syn::Path>> {
    let array: syn::ExprArray = input.parse()?;
    if array.elems.is_empty() {
        return Err(syn::Error::new(
            array.span(),
            format!("{name} must not be empty"),
        ));
    }
    array
        .elems
        .into_iter()
        .map(|element| match element {
            Expr::Path(path) => Ok(path.path),
            other => Err(syn::Error::new(
                other.span(),
                format!("{name} entries must be paths"),
            )),
        })
        .collect()
}

/// Return the tool name of a path to a delegated tool function.
pub fn path_name(path: &syn::Path) -> String {
    let last = path.segments.last().expect("a path has a segment");
    last.ident.unraw().to_string()
}

/// Return the tool name of a function.
fn tool_name(ident: &syn::Ident) -> Result<String> {
    let name = ident.unraw().to_string();
    if name.is_ascii() && name.len() <= MAX_TOOL_NAME {
        Ok(name)
    } else {
        Err(syn::Error::new(
            ident.span(),
            format!("a tool name must be ASCII, with at most {MAX_TOOL_NAME} characters"),
        ))
    }
}

/// Collect doc comment strings from attributes, preserving paragraph breaks.
///
/// Consecutive non-blank doc lines are joined with `\n`; runs of blank doc
/// lines become a single blank line so paragraphs stay separated.
pub fn extract_doc_comment(attrs: &[syn::Attribute]) -> String {
    let mut docs: Vec<String> = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("doc")
            && let Meta::NameValue(meta) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) = &meta.value
        {
            let doc = s.value();
            let doc = doc.trim();
            if doc.is_empty() {
                if docs.last().is_some_and(|line| !line.is_empty()) {
                    docs.push(String::new());
                }
            } else {
                docs.push(doc.to_string());
            }
        }
    }
    while docs.last().is_some_and(|line| line.is_empty()) {
        docs.pop();
    }
    docs.join("\n")
}

/// Determine if the type is `ServerCtx` or a reference to it.
fn is_server_ctx_type(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Reference(reference) => is_server_ctx_type(&reference.elem),
        syn::Type::Path(type_path) => type_path
            .path
            .segments
            .last()
            .map(|segment| segment.ident == "ServerCtx")
            .unwrap_or(false),
        _ => false,
    }
}

/// Determine if the type is the unit `()`.
fn is_unit_type(ty: &syn::Type) -> bool {
    matches!(ty, syn::Type::Tuple(tuple) if tuple.elems.is_empty())
}

/// Return the final path segment identifier for a type.
fn type_path_last_ident(ty: &syn::Type) -> Option<&syn::Ident> {
    match ty {
        syn::Type::Reference(reference) => type_path_last_ident(&reference.elem),
        syn::Type::Path(type_path) => type_path.path.segments.last().map(|segment| &segment.ident),
        _ => None,
    }
}

/// Return true when a type's final path segment matches the expected name.
pub fn type_path_ends_with(ty: &syn::Type, expected: &str) -> bool {
    type_path_last_ident(ty)
        .map(|ident| ident == expected)
        .unwrap_or(false)
}

/// Whether a parameter attribute is harvested onto generated flat-argument
/// structs.
fn is_flat_param_attr(attr: &syn::Attribute) -> bool {
    ["serde", "schemars", "doc", "mcp"]
        .iter()
        .any(|name| attr.path().is_ident(name))
}

/// Return the attributes of a flat parameter for its generated field: the
/// serde, schemars, and doc attributes, with each `#[mcp(...)]` lowered.
fn filter_flat_param_attrs(attrs: &[syn::Attribute]) -> Result<Vec<syn::Attribute>> {
    let attrs: Vec<_> = attrs
        .iter()
        .filter(|attr| is_flat_param_attr(attr))
        .cloned()
        .collect();
    lower_mcp_attrs(&attrs)
}

/// Lower each `#[mcp(header = "Name")]` in `attrs` to the schemars
/// `x-mcp-header` extension, and keep the other attributes.
///
/// The name must be a non-empty HTTP token: the modern HTTP transport sends
/// the argument in the header `Mcp-Param-Name`.
pub fn lower_mcp_attrs(attrs: &[syn::Attribute]) -> Result<Vec<syn::Attribute>> {
    let mut lowered = Vec::with_capacity(attrs.len());
    for attr in attrs {
        if !attr.path().is_ident("mcp") {
            lowered.push(attr.clone());
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("header") {
                return Err(meta.error("unknown mcp attribute; expected `header = \"Name\"`"));
            }
            let name: syn::LitStr = meta.value()?.parse()?;
            let value = name.value();
            let token =
                |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte);
            if value.is_empty() || !value.bytes().all(token) {
                return Err(syn::Error::new(
                    name.span(),
                    "a header name must be a non-empty HTTP token, such as \"Region\"",
                ));
            }
            lowered.push(syn::parse_quote! { #[schemars(extend("x-mcp-header" = #name))] });
            Ok(())
        })?;
    }
    Ok(lowered)
}

/// Remove the harvested attributes from the parameters of a tool
/// signature, which may not carry them.
fn strip_param_attrs(signature: &mut syn::Signature) {
    for input in &mut signature.inputs {
        let syn::FnArg::Typed(pat_type) = input else {
            continue;
        };
        if is_server_ctx_type(&pat_type.ty) {
            continue;
        }
        pat_type.attrs.retain(|attr| !is_flat_param_attr(attr));
    }
}

/// Remove the consumed attributes from the `#[tool]` and `#[group]` methods
/// of an impl block, and from the parameters of the tools.
///
/// Serde, schemars, and doc attributes on tool parameters feed the generated
/// flat-argument structs; they are not legal on function parameters, so they
/// must not survive in the re-emitted impl block.
fn strip_method_attrs(impl_block: &mut ItemImpl) {
    for item in &mut impl_block.items {
        let ImplItem::Fn(method) = item else { continue };
        if method.attrs.iter().any(|attr| attr.path().is_ident("tool")) {
            strip_param_attrs(&mut method.sig);
        }
        method
            .attrs
            .retain(|attr| !attr.path().is_ident("tool") && !attr.path().is_ident("group"));
    }
}

/// Parse a flat parameter definition from a typed function argument.
fn parse_flat_param(param: &syn::PatType) -> Result<FlatParam> {
    let ident = match param.pat.as_ref() {
        syn::Pat::Ident(pat_ident) if pat_ident.subpat.is_none() => pat_ident.ident.clone(),
        _ => {
            return Err(syn::Error::new(
                param.pat.span(),
                "flat tool parameters must be simple identifiers",
            ));
        }
    };

    Ok(FlatParam {
        ident,
        ty: (*param.ty).clone(),
        attrs: filter_flat_param_attrs(&param.attrs)?,
    })
}

/// Parse a boolean literal from an expression.
fn parse_bool_lit(expr: &Expr) -> Result<bool> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Bool(b), ..
    }) = expr
    {
        Ok(b.value())
    } else {
        Err(syn::Error::new(expr.span(), "expected a boolean literal"))
    }
}

/// Parse a string literal from an expression.
fn parse_string_lit(expr: &Expr) -> Result<String> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Str(s), ..
    }) = expr
    {
        Ok(s.value())
    } else {
        Err(syn::Error::new(expr.span(), "expected a string literal"))
    }
}

/// Parse an identifier from a string literal or path expression.
pub fn parse_ident_from_expr(expr: &Expr) -> Result<syn::Ident> {
    match expr {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => syn::parse_str::<syn::Ident>(&s.value()).map_err(|_| {
            syn::Error::new(expr.span(), "expected a valid identifier string literal")
        }),
        Expr::Path(path) => path
            .path
            .get_ident()
            .cloned()
            .ok_or_else(|| syn::Error::new(expr.span(), "expected an identifier")),
        _ => Err(syn::Error::new(
            expr.span(),
            "expected a string literal or identifier",
        )),
    }
}

/// Parse icon strings from an attribute expression.
fn parse_icons_from_expr(expr: &Expr) -> Result<Vec<String>> {
    match expr {
        Expr::Array(array) => array.elems.iter().map(parse_string_lit).collect(),
        _ => Err(syn::Error::new(
            expr.span(),
            "icons must be an array of string literals",
        )),
    }
}

/// Parse an `output_schema` type path from an attribute expression.
fn parse_output_schema_type(expr: &Expr) -> Result<syn::Type> {
    match expr {
        Expr::Path(path) => Ok(syn::Type::Path(syn::TypePath {
            qself: path.qself.clone(),
            path: path.path.clone(),
        })),
        Expr::Group(group) => parse_output_schema_type(group.expr.as_ref()),
        _ => Err(syn::Error::new(
            expr.span(),
            "output_schema must be a type path",
        )),
    }
}

/// Parse tool metadata from a #[tool(...)] attribute.
fn parse_tool_attrs(attrs: &[syn::Attribute]) -> Result<Option<ToolAttrs>> {
    let mut tool_attrs = ToolAttrs::default();
    let mut found = false;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("tool")) {
        found = true;
        for meta in parse_attr_metas(attr, "#[tool]")? {
            match &meta {
                Meta::Path(path) => parse_tool_flag(&mut tool_attrs, path, true)?,
                Meta::NameValue(meta) => parse_tool_value(&mut tool_attrs, meta)?,
                Meta::List(list) if list.path.is_ident("icons") => {
                    let icons =
                        list.parse_args_with(Punctuated::<Expr, syn::Token![,]>::parse_terminated)?;
                    for icon in &icons {
                        tool_attrs.icons.push(parse_string_lit(icon)?);
                    }
                }
                Meta::List(list) => return Err(unknown_argument("#[tool]", &list.path)),
            }
        }
    }
    Ok(found.then_some(tool_attrs))
}

/// Set the flag `path` of a tool.
fn parse_tool_flag(attrs: &mut ToolAttrs, path: &syn::Path, value: bool) -> Result<()> {
    match argument_name(path).as_str() {
        "read_only" => attrs.read_only = Some(value),
        "destructive" => attrs.destructive = Some(value),
        "idempotent" => attrs.idempotent = Some(value),
        "open_world" => attrs.open_world = Some(value),
        "always" => attrs.always = value,
        "flat" => attrs.flat = value,
        _ => return Err(unknown_argument("#[tool]", path)),
    }
    Ok(())
}

/// Set the `name = value` argument `meta` of a tool.
fn parse_tool_value(attrs: &mut ToolAttrs, meta: &syn::MetaNameValue) -> Result<()> {
    let value = &meta.value;
    match argument_name(&meta.path).as_str() {
        "title" => attrs.title = Some(parse_string_lit(value)?),
        "output_schema" => attrs.output_schema = Some(parse_output_schema_type(value)?),
        "description" => attrs.description = Some(value.clone()),
        "input_schema" => attrs.input_schema = Some(value.clone()),
        "icon" => attrs.icons.push(parse_string_lit(value)?),
        "icons" => attrs.icons.extend(parse_icons_from_expr(value)?),
        "task_support" => {
            return Err(syn::Error::new(
                meta.path.span(),
                "task_support was removed: a tool answers with a task by returning \
                 Task or CallToolResponse::Task when ServerCtx::accepts_tasks holds",
            ));
        }
        _ => {
            // An unknown name is the error to report, whatever its value is.
            let flag = parse_bool_lit(value);
            parse_tool_flag(attrs, &meta.path, *flag.as_ref().unwrap_or(&true))?;
            flag?;
        }
    }
    Ok(())
}

/// Return the name of an attribute argument, or an empty name for a path of
/// several segments.
fn argument_name(path: &syn::Path) -> String {
    path.get_ident()
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// The error for an argument that the attribute `label` does not have.
fn unknown_argument(label: &str, path: &syn::Path) -> syn::Error {
    syn::Error::new(
        path.span(),
        format!("Unknown {label} argument: {}", argument_name(path)),
    )
}

/// Parse the comma-separated metas of an attribute, allowing a bare path.
fn parse_attr_metas(attr: &syn::Attribute, label: &str) -> Result<Vec<Meta>> {
    match &attr.meta {
        Meta::Path(_) => Ok(Vec::new()),
        Meta::List(list) => Ok(list
            .parse_args_with(Punctuated::<Meta, syn::Token![,]>::parse_terminated)?
            .into_iter()
            .collect()),
        Meta::NameValue(meta) => Err(syn::Error::new(
            meta.span(),
            format!("{label} does not support name-value syntax"),
        )),
    }
}

/// Parse group metadata from `#[group(...)]` or `#[tmcp_group_meta(...)]`
/// attributes.
///
/// This is the single grammar for group metadata: it is used both by
/// `#[derive(Group)]` (all keys) and by `#[group]` factory methods (which
/// accept only the `name` key).
pub fn parse_group_meta(attrs: &[syn::Attribute]) -> Result<Option<GroupMeta>> {
    let mut meta = GroupMeta::default();
    let mut found = false;

    for attr in attrs {
        if !(attr.path().is_ident("tmcp_group_meta") || attr.path().is_ident("group")) {
            continue;
        }
        found = true;

        for item in parse_attr_metas(attr, "#[group]")? {
            let Meta::NameValue(item) = &item else {
                return Err(syn::Error::new(
                    item.span(),
                    "#[group] arguments have the form `name = value`",
                ));
            };
            let value = &item.value;
            match argument_name(&item.path).as_str() {
                "name" => meta.name = Some(parse_string_lit(value)?),
                "description" => meta.description = Some(parse_string_lit(value)?),
                "show_deactivator" => meta.show_deactivator = Some(parse_bool_lit(value)?),
                "on_activate" => meta.on_activate = Some(parse_ident_from_expr(value)?),
                "on_deactivate" => meta.on_deactivate = Some(parse_ident_from_expr(value)?),
                _ => return Err(unknown_argument("#[group]", &item.path)),
            }
        }
    }

    Ok(found.then_some(meta))
}

/// Return the declared return type of a tool, and the `T` of a
/// `ToolResult<T>`.
fn parse_tool_return(signature: &syn::Signature) -> Result<(syn::Type, Option<syn::Type>)> {
    let refuse = |span| {
        let message = "a tool must return ToolResult<T>, or a Result of schema::CallToolResult, \
                       schema::Task, or schema::CallToolResponse";
        Err(syn::Error::new(span, message))
    };
    let syn::ReturnType::Type(_, ty) = &signature.output else {
        return refuse(signature.ident.span());
    };
    let syn::Type::Path(path) = ty.as_ref() else {
        return refuse(ty.span());
    };
    let segment = path.path.segments.last().expect("a path has a segment");
    let success = match &segment.arguments {
        syn::PathArguments::AngleBracketed(arguments) => {
            arguments.args.iter().find_map(|argument| match argument {
                syn::GenericArgument::Type(ty) => Some(ty),
                _ => None,
            })
        }
        _ => None,
    };
    let output = match (segment.ident.to_string().as_str(), success) {
        ("ToolResult", success) => success.cloned(),
        ("Result", Some(success)) => {
            let responses = ["CallToolResult", "Task", "CallToolResponse"];
            if !responses
                .iter()
                .any(|response| type_path_ends_with(success, response))
            {
                return refuse(success.span());
            }
            None
        }
        _ => return refuse(ty.span()),
    };
    Ok((ty.as_ref().clone(), output))
}

/// Parse the parameters after a receiver or state argument, and return
/// whether the first is the context.
fn parse_tool_params(signature: &syn::Signature, attrs: &ToolAttrs) -> Result<(bool, ParamsKind)> {
    let mut params: Vec<_> = signature
        .inputs
        .iter()
        .skip(1)
        .filter_map(|input| match input {
            syn::FnArg::Typed(param) => Some(param),
            syn::FnArg::Receiver(_) => None,
        })
        .collect();
    let has_ctx = params.first().is_some_and(|param| {
        matches!(*param.ty, syn::Type::Reference(_)) && is_server_ctx_type(&param.ty)
    });
    if has_ctx {
        params.remove(0);
    }
    if let Some(param) = params.iter().find(|param| is_server_ctx_type(&param.ty)) {
        return Err(syn::Error::new(
            param.ty.span(),
            "a tool takes one context parameter, `&ServerCtx`, before its other parameters",
        ));
    }
    let kind = match params.as_slice() {
        [] if attrs.flat => {
            return Err(syn::Error::new(
                signature.ident.span(),
                "#[tool(flat)] requires at least one non-context parameter",
            ));
        }
        [] => ParamsKind::None,
        [param] if !attrs.flat && is_unit_type(&param.ty) => ParamsKind::Unit,
        [param] if !attrs.flat => ParamsKind::Typed(param.ty.clone()),
        params => ParamsKind::Flat(
            params
                .iter()
                .map(|param| parse_flat_param(param))
                .collect::<Result<_>>()?,
        ),
    };
    Ok((has_ctx, kind))
}

/// Parse the signature and docs of a tool whose first parameter is checked.
fn parse_tool(
    signature: &syn::Signature,
    docs: &[syn::Attribute],
    attrs: ToolAttrs,
) -> Result<ToolMethod> {
    if signature.asyncness.is_none() {
        return Err(syn::Error::new(
            signature.fn_token.span(),
            "tool functions must be async",
        ));
    }
    let (has_ctx, params_kind) = parse_tool_params(signature, &attrs)?;
    let (return_ty, output) = parse_tool_return(signature)?;
    Ok(ToolMethod {
        ident: signature.ident.clone(),
        name: tool_name(&signature.ident)?,
        docs: extract_doc_comment(docs),
        has_ctx,
        params_kind,
        return_ty,
        output,
        attrs,
    })
}

/// Check that a dispatched method takes `&self`: the generated code calls it
/// through a shared reference.
fn check_self_receiver(signature: &syn::Signature, role: &str) -> Result<()> {
    match signature.inputs.first() {
        Some(syn::FnArg::Receiver(receiver))
            if receiver.reference.is_some() && receiver.mutability.is_none() =>
        {
            Ok(())
        }
        Some(syn::FnArg::Receiver(receiver)) => Err(syn::Error::new(
            receiver.span(),
            format!("{role} methods take &self; use interior mutability for state"),
        )),
        _ => Err(syn::Error::new(
            signature.ident.span(),
            format!("{role} methods take &self"),
        )),
    }
}

/// Parse a tool method from an impl item if it has a #[tool] attribute.
fn parse_tool_method(method: &syn::ImplItemFn) -> Result<Option<ToolMethod>> {
    let Some(attrs) = parse_tool_attrs(&method.attrs)? else {
        return Ok(None);
    };
    check_self_receiver(&method.sig, "tool")?;
    parse_tool(&method.sig, &method.attrs, attrs).map(Some)
}

/// Return a free tool function without the harvested attributes of its
/// parameters, for re-emission.
pub fn strip_free_tool_function(function: &syn::ItemFn) -> syn::ItemFn {
    let mut function = function.clone();
    strip_param_attrs(&mut function.sig);
    function
}

/// Parse a free function tagged as a delegated tool.
pub fn parse_free_tool_function(
    attr: &proc_macro2::TokenStream,
    function: &syn::ItemFn,
) -> Result<FreeToolInfo> {
    if !function.sig.generics.params.is_empty() || function.sig.generics.where_clause.is_some() {
        return Err(syn::Error::new(
            function.sig.generics.span(),
            "delegated tool functions must not be generic",
        ));
    }
    let synthetic: syn::Attribute = if attr.is_empty() {
        syn::parse_quote!(#[tool])
    } else {
        syn::parse_quote!(#[tool(#attr)])
    };
    let attrs = parse_tool_attrs(&[synthetic])?.expect("synthetic tool attribute");
    let state = match function.sig.inputs.first() {
        Some(syn::FnArg::Typed(state)) => state.ty.as_ref(),
        Some(syn::FnArg::Receiver(_)) => {
            return Err(syn::Error::new(
                function.sig.ident.span(),
                "a #[tool] method must be in an impl block with #[mcp_server] or #[group]",
            ));
        }
        None => {
            return Err(syn::Error::new(
                function.sig.ident.span(),
                "delegated tool functions must take a shared state reference first",
            ));
        }
    };
    match state {
        syn::Type::Reference(reference) if reference.mutability.is_none() => Ok(FreeToolInfo {
            tool: parse_tool(&function.sig, &function.attrs, attrs)?,
            state_ty: (*reference.elem).clone(),
        }),
        _ => Err(syn::Error::new(
            state.span(),
            "delegated tool state must be a shared reference",
        )),
    }
}

/// Parse a group factory method from an impl item if it has a #[group]
/// attribute.
fn parse_group_method(method: &syn::ImplItemFn) -> Result<Option<GroupMethod>> {
    let Some(meta) = parse_group_meta(&method.attrs)? else {
        return Ok(None);
    };

    if meta.description.is_some()
        || meta.show_deactivator.is_some()
        || meta.on_activate.is_some()
        || meta.on_deactivate.is_some()
    {
        return Err(syn::Error::new(
            method.sig.span(),
            "#[group] on methods only supports the `name` key; set other group metadata on \
             the group type's #[derive(Group)]",
        ));
    }

    if method.sig.asyncness.is_some() {
        return Err(syn::Error::new(
            method.sig.span(),
            "group methods must be synchronous",
        ));
    }

    check_self_receiver(&method.sig, "group")?;
    if let Some(param) = method.sig.inputs.get(1) {
        return Err(syn::Error::new(
            param.span(),
            "group methods must not take additional parameters",
        ));
    }

    if matches!(method.sig.output, syn::ReturnType::Default) {
        return Err(syn::Error::new(
            method.sig.ident.span(),
            "group methods must return a group type",
        ));
    }

    Ok(Some(GroupMethod {
        ident: method.sig.ident.clone(),
        segment: meta.name,
    }))
}

/// Collect the type and const parameter identifiers declared on an impl block.
pub fn generic_param_idents(generics: &syn::Generics) -> Vec<&syn::Ident> {
    generics
        .params
        .iter()
        .filter_map(|param| match param {
            syn::GenericParam::Type(param) => Some(&param.ident),
            syn::GenericParam::Const(param) => Some(&param.ident),
            syn::GenericParam::Lifetime(_) => None,
        })
        .collect()
}

/// Check whether a token stream mentions any of the given identifiers.
pub fn tokens_mention_ident(tokens: TokenStream, idents: &[&syn::Ident]) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Ident(ident) => idents.iter().any(|target| **target == ident),
        proc_macro2::TokenTree::Group(group) => tokens_mention_ident(group.stream(), idents),
        _ => false,
    })
}

/// Reject flat tool parameters whose types mention impl generic parameters.
///
/// Flat parameters are lifted into a standalone arguments struct emitted next
/// to the impl block, where the impl's generic parameters are not in scope.
fn validate_flat_params(info: &ServerInfo) -> Result<()> {
    let idents = generic_param_idents(&info.generics);
    if idents.is_empty() {
        return Ok(());
    }
    for tool in &info.tools {
        let ParamsKind::Flat(params) = &tool.params_kind else {
            continue;
        };
        for param in params {
            let ty = &param.ty;
            if tokens_mention_ident(quote! { #ty }, &idents) {
                return Err(syn::Error::new(
                    param.ty.span(),
                    "flat tool parameters cannot use the impl block's generic parameters; \
                     use a typed params struct instead",
                ));
            }
        }
    }
    Ok(())
}

/// Parse a server impl block and gather tool metadata.
pub fn parse_impl_block(input: &TokenStream) -> Result<(ItemImpl, ServerInfo)> {
    let mut impl_block = syn::parse2::<ItemImpl>(input.clone())?;

    // Extract the server type name from the last path segment of the self type.
    let struct_name = match &*impl_block.self_ty {
        syn::Type::Path(type_path) => type_path
            .path
            .segments
            .last()
            .ok_or_else(|| syn::Error::new(impl_block.self_ty.span(), "Invalid type name"))?
            .ident
            .unraw()
            .to_string(),
        _ => {
            return Err(syn::Error::new(
                impl_block.self_ty.span(),
                "Expected a struct or type name",
            ));
        }
    };
    let self_ty = (*impl_block.self_ty).clone();
    let generics = impl_block.generics.clone();

    // Extract description from doc comment
    let description = extract_doc_comment(&impl_block.attrs);

    // Extract tool and group methods
    let mut tools = Vec::new();
    let mut groups = Vec::new();
    for item in &impl_block.items {
        let ImplItem::Fn(method) = item else {
            continue;
        };
        let tool = parse_tool_method(method)?;
        let group = parse_group_method(method)?;
        if tool.is_some() && group.is_some() {
            return Err(syn::Error::new(
                method.sig.span(),
                "methods cannot be both #[tool] and #[group]",
            ));
        }
        if let Some(tool) = tool {
            tools.push(tool);
        } else if let Some(group) = group {
            groups.push(group);
        }
    }

    let mut seen_names = HashSet::new();
    for tool in &tools {
        if !seen_names.insert(tool.name.as_str()) {
            return Err(syn::Error::new(
                tool.ident.span(),
                format!("duplicate tool name `{}`", tool.name),
            ));
        }
    }

    strip_method_attrs(&mut impl_block);

    let info = ServerInfo {
        self_ty,
        generics,
        struct_name,
        description,
        tools,
        groups,
    };
    validate_flat_params(&info)?;

    Ok((impl_block, info))
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn mcp_header_attributes_lower_to_the_schema_extension() {
        let attrs = vec![
            syn::parse_quote! { #[doc = " The region."] },
            syn::parse_quote! { #[mcp(header = "Region")] },
        ];
        let lowered = lower_mcp_attrs(&attrs).unwrap();
        let expected: syn::Attribute =
            syn::parse_quote! { #[schemars(extend("x-mcp-header" = "Region"))] };
        assert_eq!(lowered[1], expected);

        for bad in [
            syn::parse_quote! { #[mcp(header = "Bad Name")] },
            syn::parse_quote! { #[mcp(header = "")] },
            syn::parse_quote! { #[mcp(other = "x")] },
        ] {
            assert!(lower_mcp_attrs(&[bad]).is_err());
        }
    }

    #[test]
    fn test_doc_extraction() {
        let attrs = vec![
            syn::parse_quote! { #[doc = " First line"] },
            syn::parse_quote! { #[doc = " Second line"] },
            syn::parse_quote! { #[doc = ""] },
            syn::parse_quote! { #[doc = " Third line"] },
        ];

        let result = extract_doc_comment(&attrs);
        assert_eq!(result, "First line\nSecond line\n\nThird line");
    }

    #[test]
    fn test_doc_extraction_trims_and_collapses_blank_lines() {
        let attrs = vec![
            syn::parse_quote! { #[doc = ""] },
            syn::parse_quote! { #[doc = " Paragraph one"] },
            syn::parse_quote! { #[doc = ""] },
            syn::parse_quote! { #[doc = ""] },
            syn::parse_quote! { #[doc = " Paragraph two"] },
            syn::parse_quote! { #[doc = ""] },
        ];

        let result = extract_doc_comment(&attrs);
        assert_eq!(result, "Paragraph one\n\nParagraph two");
    }

    #[test]
    fn test_parse_tool_method_valid() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            /// This is a test tool
            async fn test_tool(&self, context: &ServerCtx, params: TestParams) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };

        let result = parse_tool_method(&method).unwrap();
        assert!(result.is_some());

        let tool = result.unwrap();
        assert_eq!(tool.name, "test_tool");
        assert_eq!(tool.docs, "This is a test tool");
    }

    #[test]
    fn an_output_schema_can_be_an_associated_type() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool(output_schema = <Params as Api>::Output)]
            async fn test_tool(&self, params: Params) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };
        let tool = parse_tool_method(&method).unwrap().unwrap();
        let output: syn::Type = syn::parse_quote!(<Params as Api>::Output);
        assert_eq!(tool.attrs.output_schema, Some(output));
    }

    #[test]
    fn test_parse_tool_method_not_async() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            fn test_tool(&self, context: &ServerCtx, params: TestParams) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };

        let result = parse_tool_method(&method);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("must be async"));
    }

    #[test]
    fn test_parse_tool_method_wrong_params() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            async fn test_tool(&self, context: &ServerCtx, other: &ServerCtx) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };

        let result = parse_tool_method(&method);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("a tool takes one context parameter")
        );
    }

    #[test]
    fn test_parse_tool_method_flat_params() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            async fn test_tool(&self, _ctx: &ServerCtx, a: i32, b: i32) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };

        let tool = parse_tool_method(&method).unwrap().unwrap();
        assert!(matches!(tool.params_kind, ParamsKind::Flat(_)));
    }

    #[test]
    fn test_parse_tool_method_flat_single_arg() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool(flat)]
            async fn test_tool(&self, value: String) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };

        let tool = parse_tool_method(&method).unwrap().unwrap();
        assert!(matches!(tool.params_kind, ParamsKind::Flat(_)));
    }

    #[test]
    fn test_parse_tool_method_flat_pattern_error() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool(flat)]
            async fn test_tool(&self, _ctx: &ServerCtx, (a, b): (i32, i32)) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };

        let result = parse_tool_method(&method);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("flat tool parameters must be simple identifiers")
        );
    }

    #[test]
    fn test_parse_tool_method_rejects_mut_self() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            async fn test_tool(&self, context: &ServerCtx, params: TestParams) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };
        assert!(parse_tool_method(&method).unwrap().is_some());

        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            async fn test_tool(&mut self, context: &ServerCtx, params: TestParams) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };
        let err = parse_tool_method(&method).unwrap_err();
        assert!(
            err.to_string()
                .contains("tool methods take &self; use interior mutability for state")
        );
    }

    #[test]
    fn test_parse_tool_method_raw_ident() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            async fn r#move(&self, params: TestParams) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };

        let tool = parse_tool_method(&method).unwrap().unwrap();
        assert_eq!(tool.name, "move");
        assert_eq!(tool.ident.to_string(), "r#move");
    }

    #[test]
    fn task_support_is_refused_with_a_pointer() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool(task_support = "optional")]
            async fn test_tool(&self, params: TestParams) -> Result<schema::CallToolResult> {
                Ok(schema::CallToolResult::new())
            }
        };
        let err = parse_tool_method(&method).unwrap_err();
        assert!(err.to_string().contains("task_support was removed"));
    }

    #[test]
    fn test_group_method_rejects_derive_only_keys() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[group(description = "nope")]
            fn child(&self) -> Child {
                Child
            }
        };

        let err = parse_group_method(&method).unwrap_err();
        assert!(err.to_string().contains("only supports the `name` key"));
    }

    #[test]
    fn test_duplicate_tool_names_rejected() {
        let input = quote! {
            impl TestServer {
                #[tool]
                async fn echo(&self, params: EchoParams) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }

                #[tool]
                async fn echo(&self, params: OtherParams) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }
            }
        };

        let err = parse_impl_block(&input).unwrap_err();
        assert!(err.to_string().contains("duplicate tool name `echo`"));
    }

    #[test]
    fn test_flat_param_attrs_stripped_from_impl() {
        let input = quote! {
            impl TestServer {
                #[tool]
                async fn label(
                    &self,
                    /// The label text
                    text: String,
                    #[serde(default)] count: i64,
                ) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }
            }
        };

        let (impl_block, info) = parse_impl_block(&input).unwrap();

        let ParamsKind::Flat(params) = &info.tools[0].params_kind else {
            panic!("expected flat params");
        };
        assert_eq!(params[0].attrs.len(), 1);
        assert_eq!(params[1].attrs.len(), 1);

        let impl_str = quote! { #impl_block }.to_string();
        assert!(!impl_str.contains("serde"));
        assert!(!impl_str.contains("The label text"));
    }

    #[test]
    fn test_parse_impl_block() {
        let input = quote! {
            /// Test server implementation
            impl TestServer {
                #[tool]
                /// Echo tool
                async fn echo(&self, context: &ServerCtx, params: EchoParams) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }

                #[tool]
                async fn ping(&self, context: &ServerCtx, params: PingParams) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }

                // This method should be ignored
                async fn helper(&self) -> String {
                    "helper".to_string()
                }
            }
        };

        let (_, info) = parse_impl_block(&input).unwrap();
        assert_eq!(info.struct_name, "TestServer");
        assert_eq!(info.description, "Test server implementation");
        assert_eq!(info.tools.len(), 2);
        assert!(info.groups.is_empty());
        assert_eq!(info.tools[0].name, "echo");
        assert_eq!(info.tools[0].docs, "Echo tool");
        assert_eq!(info.tools[1].name, "ping");
    }

    #[test]
    fn test_parse_tool_method_no_params() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            async fn test_tool(&self, _context: &ServerCtx) -> ToolResult {
                Ok(schema::CallToolResult::new())
            }
        };

        let tool = parse_tool_method(&method).unwrap().unwrap();
        assert!(matches!(tool.params_kind, ParamsKind::None));
        assert_eq!(tool.output, None);
    }

    #[test]
    fn test_parse_tool_method_unit_params() {
        let method: syn::ImplItemFn = syn::parse_quote! {
            #[tool]
            async fn test_tool(&self, _context: &ServerCtx, _params: ()) -> ToolResult {
                Ok(schema::CallToolResult::new())
            }
        };

        let tool = parse_tool_method(&method).unwrap().unwrap();
        assert!(matches!(tool.params_kind, ParamsKind::Unit));
        assert_eq!(tool.output, None);
    }
}
