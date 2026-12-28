//! Expansion of `#[mcp_server]` impl blocks.

use std::collections::HashSet;

use heck::ToSnakeCase;
use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote};
use syn::{Error, Expr, ItemImpl, Result, ext::IdentExt, spanned::Spanned};

use crate::{
    codegen::{
        dispatch::{dispatch, register_groups},
        tool::{descriptor_path, flat_args_struct, tool_expr},
    },
    handler::check_state_fn,
    model::{ServerInfo, ServerMacroArgs},
    parse::{generic_param_idents, parse_impl_block, path_name, tokens_mention_ident},
};

/// Parse the `#[mcp_server]` macro inputs and emit the expanded tokens.
pub fn expand_mcp_server(attr: TokenStream, input: &TokenStream) -> Result<TokenStream> {
    let args = syn::parse2::<ServerMacroArgs>(attr)?;
    let (impl_block, info) = parse_impl_block(input)?;
    check_arguments(&args, &info, &impl_block)?;

    let has_tools =
        !(info.tools.is_empty() && args.tools.is_empty() && args.tool_groups.is_empty());
    let (tool_methods, registration) = match &args.toolset {
        Some(toolset) => toolset_methods(&info, &args, toolset),
        None if has_tools => (fixed_methods(&info, &args), TokenStream::new()),
        None => Default::default(),
    };
    // A ToolSet fills on the first request that reads it.
    let prologue = args
        .toolset
        .as_ref()
        .map(|_| quote! { self.__ensure_tools_registered()?; })
        .unwrap_or_default();
    let callbacks = args
        .callbacks
        .iter()
        .map(|callback| {
            let prologue = (callback.method == "describe").then_some(&prologue);
            callback.expand(&impl_block, prologue)
        })
        .collect::<Result<Vec<_>>>()?;
    let describe = (!args
        .callbacks
        .iter()
        .any(|callback| callback.method == "describe"))
    .then(|| describe_method(&info, &args, has_tools, &prologue));

    let tasks = args.tasks.as_ref().map(tasks_method);

    let args_structs = info
        .tools
        .iter()
        .filter_map(|tool| flat_args_struct(tool, &info.struct_name));
    let names = info.tools.iter().map(|tool| &tool.name);
    let self_ty = &info.self_ty;
    let (impl_generics, _, where_clause) = info.generics.split_for_impl();

    Ok(quote! {
        #(#args_structs)*
        #impl_block

        impl #impl_generics #self_ty #where_clause {
            /// Exact names of tools declared as methods on this server.
            pub const NAMES: &'static [&'static str] = &[#(#names),*];

            #registration
        }

        #[::tmcp::__private::async_trait::async_trait]
        impl #impl_generics ::tmcp::ServerHandler for #self_ty #where_clause {
            #describe
            #tasks
            #(#callbacks)*
            #tool_methods
        }
    })
}

/// Check the macro arguments against each other and the impl block.
fn check_arguments(args: &ServerMacroArgs, info: &ServerInfo, impl_block: &ItemImpl) -> Result<()> {
    let delegated = args.tools.first().or(args.tool_groups.first());
    match (delegated, &args.tool_state_fn) {
        (Some(path), None) => {
            return Err(Error::new(
                path.span(),
                "delegated tools and tool groups require tool_state_fn",
            ));
        }
        (None, Some(function)) => {
            return Err(Error::new(
                function.span(),
                "tool_state_fn requires at least one entry in tools or tool_groups",
            ));
        }
        (Some(_), Some(function)) => check_state_fn(impl_block, function)?,
        (None, None) => {}
    }
    if let (Some(param), None) = (&args.tool_state_param, &args.tool_state_fn) {
        return Err(Error::new(
            param.name.span(),
            "tool_state_param requires tool_state_fn",
        ));
    }
    let mut names: HashSet<_> = info.tools.iter().map(|tool| tool.name.clone()).collect();
    if let Some(path) = args
        .tools
        .iter()
        .find(|path| !names.insert(path_name(path)))
    {
        return Err(Error::new(
            path.span(),
            format!("duplicate tool name `{}`", path_name(path)),
        ));
    }
    if args.toolset.is_some() {
        return Ok(());
    }
    if let Some(group) = info.groups.first() {
        return Err(Error::new(
            group.ident.span(),
            "#[group] methods require #[mcp_server(toolset = field)]",
        ));
    }
    if info.tools.is_empty() && delegated.is_none() && args.resources().is_none() {
        return Err(Error::new(
            info.self_ty.span(),
            "No tool methods, delegated tools, tool groups, or resource callbacks found. Use \
             #[tool], tools, tool_groups, or a resource callback argument",
        ));
    }
    Ok(())
}

/// Build the expression for the definitions of the tools of a server: its
/// methods, its delegated tools, and its delegated tool groups.
fn tools_expr(info: &ServerInfo, args: &ServerMacroArgs) -> TokenStream {
    let own = info
        .tools
        .iter()
        .map(|tool| tool_expr(tool, &info.struct_name));
    let own = quote! { ::std::vec![#(#own),*] };
    if args.tools.is_empty() && args.tool_groups.is_empty() {
        return own;
    }
    let descriptors = args.tools.iter().map(descriptor_path);
    let groups = &args.tool_groups;
    let state_param = args.tool_state_param.as_ref().map(|param| {
        let (name, ty, description) = (
            param.name.unraw().to_string(),
            &param.ty,
            &param.description,
        );
        quote! {
            .map(|tool| {
                ::tmcp::__private::with_state_param::<#ty>(tool, #name, #description)
            })
        }
    });
    quote! {
        {
            let mut tools = #own;
            let delegated = [
                ::std::vec![#(#descriptors::schema()),*],
                #(<#groups as ::tmcp::ToolGroup>::schemas()),*
            ];
            tools.extend(delegated.into_iter().flatten() #state_param);
            tools
        }
    }
}

/// Build the tool methods of a server with a fixed list of tools.
///
/// A static holds the list, unless its expressions mention the generic
/// parameters of the impl block or `Self`, which a static cannot name.
fn fixed_methods(info: &ServerInfo, args: &ServerMacroArgs) -> TokenStream {
    let tools = tools_expr(info, args);
    let self_type = format_ident!("Self");
    let mut scoped = generic_param_idents(&info.generics);
    scoped.push(&self_type);
    let list = if tokens_mention_ident(tools.clone(), &scoped) {
        quote! { &::tmcp::__private::fixed_tools(#tools) }
    } else {
        quote! {
            {
                static TOOLS: ::std::sync::LazyLock<
                    ::tmcp::Result<::std::vec::Vec<::tmcp::schema::Tool>>,
                > = ::std::sync::LazyLock::new(|| ::tmcp::__private::fixed_tools(#tools));
                &TOOLS
            }
        }
    };
    let dispatch = dispatch(info, args);
    quote! {
        async fn list_tools(
            &self,
            _context: &::tmcp::ServerCtx,
            cursor: Option<::tmcp::schema::Cursor>,
        ) -> ::tmcp::Result<::tmcp::schema::ListToolsResult> {
            ::tmcp::__private::list_fixed_tools(#list, cursor)
        }

        async fn call_tool(
            &self,
            context: &::tmcp::ServerCtx,
            name: String,
            arguments: Option<::tmcp::Arguments>,
        ) -> ::tmcp::Result<::tmcp::schema::CallToolResponse> {
            let name = name.as_str();
            #dispatch
        }
    }
}

/// Build the tool methods of a server with a `ToolSet`, and the method that
/// fills the set.
fn toolset_methods(
    info: &ServerInfo,
    args: &ServerMacroArgs,
    toolset: &syn::Ident,
) -> (TokenStream, TokenStream) {
    let groups = register_groups(info, &quote! { None });
    let tools = tools_expr(info, args);
    let registration = quote! {
        #[doc(hidden)]
        fn __ensure_tools_registered(&self) -> ::tmcp::Result<()> {
            let toolset = &self.#toolset;
            toolset.ensure_registered(|| {
                #groups
                ::tmcp::__private::register_tools(toolset, #tools)
            })
        }
    };
    let dispatch = dispatch(info, args);
    let methods = quote! {
        async fn list_tools(
            &self,
            context: &::tmcp::ServerCtx,
            cursor: Option<::tmcp::schema::Cursor>,
        ) -> ::tmcp::Result<::tmcp::schema::ListToolsResult> {
            self.__ensure_tools_registered()?;
            self.#toolset.list_tools(context, cursor)
        }

        async fn call_tool(
            &self,
            context: &::tmcp::ServerCtx,
            name: String,
            arguments: Option<::tmcp::Arguments>,
        ) -> ::tmcp::Result<::tmcp::schema::CallToolResponse> {
            self.__ensure_tools_registered()?;
            let name = name.as_str();
            if let Some(handler) = self.#toolset.visible_handler(context, name)? {
                return handler(context, arguments).await.map(Into::into);
            }
            #dispatch
        }
    };
    (methods, registration)
}

/// Build the `tasks` method for a store that is a field of the server or the
/// value of an expression.
fn tasks_method(store: &Expr) -> TokenStream {
    let field = match store {
        Expr::Path(path) => path.path.get_ident(),
        _ => None,
    };
    let store = field.map_or_else(|| store.to_token_stream(), |field| quote! { self.#field });
    quote! {
        fn tasks(&self) -> Option<&::tmcp::TaskStore> {
            let store: &::tmcp::TaskStore = &#store;
            Some(store)
        }
    }
}

/// Build the default `describe` method.
fn describe_method(
    info: &ServerInfo,
    args: &ServerMacroArgs,
    has_tools: bool,
    prologue: &TokenStream,
) -> TokenStream {
    let name = args.name.as_ref().map_or_else(
        || info.struct_name.to_snake_case().to_token_stream(),
        ToTokens::to_token_stream,
    );
    let version = args.version.as_ref().map_or_else(
        || quote! { env!("CARGO_PKG_VERSION") },
        ToTokens::to_token_stream,
    );
    let tools = match (&args.toolset, has_tools) {
        (Some(_), _) => quote! { .with_tools_list_changed() },
        (None, true) => quote! { .with_tools() },
        (None, false) => TokenStream::new(),
    };
    let resources = args.resources().map(|list_changed| {
        if list_changed {
            quote! { .with_resources_list_changed() }
        } else {
            quote! { .with_resources() }
        }
    });
    let docs = (!info.description.is_empty()).then(|| info.description.to_token_stream());
    let instructions = args
        .instructions
        .as_ref()
        .map(ToTokens::to_token_stream)
        .or(docs)
        .map(|instructions| quote! { .with_instructions(#instructions) });

    quote! {
        async fn describe(
            &self,
            _context: &::tmcp::ServerCtx,
        ) -> ::tmcp::Result<::tmcp::schema::ServerDescription> {
            #prologue
            Ok(::tmcp::schema::ServerDescription::new(#name)
                .with_version(#version)
                #tools
                #resources
                #instructions)
        }
    }
}
