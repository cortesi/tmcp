//! Code for one tool: its definition, its arguments, and its call.

use proc_macro2::{Group, Span, TokenStream, TokenTree};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::{Ident, Result, ext::IdentExt, spanned::Spanned};

use crate::{
    model::{ParamsKind, ToolMethod},
    parse::{parse_free_tool_function, strip_free_tool_function},
};

/// Return a span that shows an error at `at`, and resolves names as generated
/// code.
fn span_at(at: &impl Spanned) -> Span {
    Span::call_site().located_at(at.span())
}

/// Set the span of each token.
fn at(span: Span, tokens: TokenStream) -> TokenStream {
    tokens
        .into_iter()
        .map(|token| {
            let mut token = match token {
                TokenTree::Group(group) => {
                    Group::new(group.delimiter(), at(span, group.stream())).into()
                }
                other => other,
            };
            token.set_span(span);
            token
        })
        .collect()
}

/// Return the name of the struct for the flat arguments of a tool.
fn flat_args_ident(owner: &str, tool: &ToolMethod) -> Ident {
    format_ident!("__TmcpToolArgs_{}_{}", owner, tool.name)
}

/// Build the struct for the flat arguments of a tool, if it takes them.
pub fn flat_args_struct(tool: &ToolMethod, owner: &str) -> Option<TokenStream> {
    let ParamsKind::Flat(params) = &tool.params_kind else {
        return None;
    };
    let (ident, name) = (flat_args_ident(owner, tool), &tool.name);
    let fields = params.iter().map(|param| {
        let (attrs, ident, ty) = (&param.attrs, &param.ident, &param.ty);
        quote! { #(#attrs)* #ident: #ty }
    });
    Some(quote! {
        #[doc(hidden)]
        #[allow(non_camel_case_types)]
        #[derive(
            ::tmcp::__private::serde::Deserialize,
            ::tmcp::__private::schemars::JsonSchema,
        )]
        #[serde(crate = "::tmcp::__private::serde")]
        #[schemars(crate = "::tmcp::__private::schemars", rename = #name)]
        struct #ident {
            #(#fields),*
        }
    })
}

/// Return the type that the arguments of a tool decode into, if it takes any.
fn params_type(tool: &ToolMethod, owner: &str) -> Option<TokenStream> {
    match &tool.params_kind {
        ParamsKind::None | ParamsKind::Unit => None,
        ParamsKind::Typed(ty) => Some(ty.to_token_stream()),
        ParamsKind::Flat(_) => Some(flat_args_ident(owner, tool).into_token_stream()),
    }
}

/// Build the expression for the definition of a tool.
pub fn tool_expr(tool: &ToolMethod, owner: &str) -> TokenStream {
    let attrs = &tool.attrs;
    let name = &tool.name;
    let schema = match (&attrs.input_schema, params_type(tool, owner)) {
        (Some(schema), _) => quote! { ::tmcp::schema::ToolSchema::from(#schema) },
        (None, None) => quote! { ::tmcp::schema::ToolSchema::default() },
        (None, Some(ty)) => {
            quote_spanned! {span_at(&ty)=> ::tmcp::schema::ToolSchema::from_json_schema::<#ty>() }
        }
    };
    let docs = (!tool.docs.is_empty()).then(|| tool.docs.to_token_stream());
    let description = attrs.description.as_ref().map(ToTokens::to_token_stream);
    let output = attrs
        .output_schema
        .as_ref()
        .or(tool.output.as_ref())
        .map(|ty| quote_spanned! {span_at(ty)=> ::tmcp::__private::Output::<#ty>::describe });
    let icons = (!attrs.icons.is_empty()).then(|| {
        let icons = &attrs.icons;
        quote! { [#(::tmcp::schema::Icon::new(#icons)),*] }
    });
    let hint = |value: Option<bool>| value.map(|value| value.to_token_stream());
    let setters = [
        ("with_description", description.or(docs)),
        (
            "with_title",
            attrs.title.as_ref().map(ToTokens::to_token_stream),
        ),
        ("with_read_only_hint", hint(attrs.read_only)),
        ("with_destructive_hint", hint(attrs.destructive)),
        ("with_idempotent_hint", hint(attrs.idempotent)),
        ("with_open_world_hint", hint(attrs.open_world)),
        ("with_icons", icons),
    ]
    .into_iter()
    .filter_map(|(setter, value)| {
        let setter = format_ident!("{setter}");
        value.map(|value| quote! { .#setter(#value) })
    });
    let definition = quote! { ::tmcp::schema::Tool::new(#name, #schema) #(#setters)* };
    match output {
        // The trait describes the outputs that are protocol types.
        Some(describe) => quote! {{
            #[allow(unused_imports)]
            use ::tmcp::__private::Undescribed as _;
            #describe(#definition)
        }},
        None => definition,
    }
}

/// Unwrap a `ToolResult`, or return its error as the response of the call.
pub fn or_return(result: &TokenStream) -> TokenStream {
    quote! {
        match #result {
            Ok(value) => value,
            Err(error) => return ::tmcp::__private::tool_error(error),
        }
    }
}

/// Build the statements that decode `arguments`, call `callee` with
/// `receiver` first, and return the response of the call.
pub fn tool_call(
    tool: &ToolMethod,
    owner: &str,
    callee: &TokenStream,
    receiver: Option<TokenStream>,
) -> TokenStream {
    let decode = params_type(tool, owner).map(|ty| {
        let params = or_return(&quote_spanned! {span_at(&ty)=>
            ::tmcp::__private::tool_params::<#ty>(arguments)
        });
        quote! { let params = #params; }
    });
    let context = tool.has_ctx.then(|| quote! { context });
    let params = match &tool.params_kind {
        ParamsKind::None => Vec::new(),
        ParamsKind::Unit => vec![quote! { () }],
        ParamsKind::Typed(_) => vec![quote! { params }],
        ParamsKind::Flat(params) => params
            .iter()
            .map(|param| {
                let ident = &param.ident;
                quote! { params.#ident }
            })
            .collect(),
    };
    let args = receiver.into_iter().chain(context).chain(params);
    // A type that a tool cannot return is an error of the whole call, so the
    // whole call has the span of the return type.
    let response = at(
        span_at(&tool.return_ty),
        quote! { ::tmcp::__private::ToolOutcome::into_response(#callee(#(#args),*).await) },
    );
    quote! {
        #decode
        #response
    }
}

/// Return the path of the descriptor of a delegated tool function.
pub fn descriptor_path(path: &syn::Path) -> syn::Path {
    let mut path = path.clone();
    let last = path.segments.last_mut().expect("a path has a segment");
    last.ident = descriptor_ident(&last.ident);
    path
}

/// Return the name of the descriptor of a delegated tool function.
fn descriptor_ident(function: &Ident) -> Ident {
    format_ident!("__TmcpTool_{}", function.unraw(), span = function.span())
}

/// Expand a free tool function and the descriptor with its definition and its
/// call.
pub fn expand_free_tool(attr: &TokenStream, input: &TokenStream) -> Result<TokenStream> {
    let parsed = syn::parse2::<syn::ItemFn>(input.clone())?;
    let info = parse_free_tool_function(attr, &parsed)?;
    let function = strip_free_tool_function(&parsed);
    let tool = &info.tool;
    let descriptor = descriptor_ident(&tool.ident);
    let visibility = &parsed.vis;
    let state = &info.state_ty;
    let args_struct = flat_args_struct(tool, &tool.name);
    let definition = tool_expr(tool, &tool.name);
    let call = tool_call(
        tool,
        &tool.name,
        &tool.ident.to_token_stream(),
        Some(quote! { ::std::borrow::Borrow::borrow(&state) }),
    );

    Ok(quote! {
        #function

        #args_struct

        #[doc(hidden)]
        #[allow(non_camel_case_types)]
        #visibility struct #descriptor;

        impl #descriptor {
            #[doc(hidden)]
            pub fn schema() -> ::tmcp::schema::Tool {
                #definition
            }

            #[doc(hidden)]
            pub fn call<'a, S>(
                state: S,
                context: &'a ::tmcp::ServerCtx,
                arguments: Option<::tmcp::Arguments>,
            ) -> ::tmcp::__private::ToolCallFuture<'a>
            where
                S: ::std::borrow::Borrow<#state> + Send + 'a,
                #state: Sync,
            {
                ::std::boxed::Box::pin(async move { #call })
            }
        }
    })
}
