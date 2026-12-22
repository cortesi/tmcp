//! Code that routes a call to the tools of a server or a group.

use proc_macro2::TokenStream;
use quote::quote;

use crate::{
    codegen::tool::{descriptor_path, or_return, tool_call},
    model::{GroupMethod, ServerInfo, ServerMacroArgs},
    parse::path_name,
};

/// Build the expression that calls the tool `name: &str` with `context` and
/// `arguments`: a tool or a nested group of the impl block, or a delegated
/// tool or tool group of `args`.
pub fn dispatch(info: &ServerInfo, args: &ServerMacroArgs) -> TokenStream {
    let own = info.tools.iter().map(|tool| {
        let (name, method) = (&tool.name, &tool.ident);
        let call = tool_call(tool, &info.struct_name, &quote! { self.#method }, None);
        quote! { #name => { #call } }
    });
    let resolver = &args.tool_state_fn;
    let state = or_return(&quote! { self.#resolver(arguments.as_ref()).await });
    let delegated = args.tools.iter().map(|path| {
        let name = path_name(path);
        let descriptor = descriptor_path(path);
        quote! {
            #name => {
                let state = #state;
                #descriptor::call(state, context, arguments).await
            }
        }
    });
    let tool_groups = args.tool_groups.iter().map(|group| {
        quote! {
            if <#group as ::tmcp::ToolGroup>::NAMES.contains(&name) {
                let state = #state;
                return <#group as ::tmcp::ToolGroup>::call(state, context, name, arguments).await;
            }
        }
    });
    let nested = info.groups.iter().map(|GroupMethod { ident, segment }| {
        let segment = match segment {
            Some(segment) => quote! { #segment },
            None => quote! { &::tmcp::Group::name(&group) },
        };
        quote! {
            {
                let group = self.#ident();
                if let Some(name) = ::tmcp::__private::tool_in_group(name, #segment) {
                    return ::tmcp::__private::GroupDispatch::call_tool(
                        &group, context, name, arguments,
                    )
                    .await;
                }
            }
        }
    });

    quote! {
        match name {
            #(#own)*
            #(#delegated)*
            _ => {
                #(#tool_groups)*
                #(#nested)*
                Err(::tmcp::Error::ToolNotFound(name.to_owned()))
            }
        }
    }
}

/// Build the statements that register the nested groups of an impl block in
/// `toolset`, under the group path `parent`.
pub fn register_groups(info: &ServerInfo, parent: &TokenStream) -> TokenStream {
    let groups = info.groups.iter().map(|GroupMethod { ident, segment }| {
        let segment = match segment {
            Some(segment) => quote! { Some(#segment) },
            None => quote! { None },
        };
        quote! {
            ::tmcp::__private::register_group(&self.#ident(), toolset, #parent, #segment)?;
        }
    });
    quote! { #(#groups)* }
}
