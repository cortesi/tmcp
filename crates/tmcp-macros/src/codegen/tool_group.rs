//! Expansion of static groups of delegated free tools.

use std::collections::HashSet;

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Error, Result, parse::Parse, spanned::Spanned};

use crate::{
    codegen::tool::descriptor_path,
    parse::{parse_arguments, parse_paths, path_name},
};

/// Arguments accepted by `#[tool_group]`.
struct ToolGroupArgs {
    /// Shared state type used by every delegated tool.
    state: syn::Type,
    /// Delegated tool function paths.
    tools: Vec<syn::Path>,
}

impl Parse for ToolGroupArgs {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let mut state = None;
        let mut tools = Vec::new();
        parse_arguments(input, |name| {
            if name == "state" {
                state = Some(input.parse()?);
            } else if name == "tools" {
                tools = parse_paths(name, input)?;
            } else {
                return Ok(false);
            }
            Ok(true)
        })?;
        let missing = |name| input.error(format!("missing argument: {name}"));
        if tools.is_empty() {
            return Err(missing("tools"));
        }
        let state = state.ok_or_else(|| missing("state"))?;
        Ok(Self { state, tools })
    }
}

/// Expands one static delegated-tool group.
pub fn expand_tool_group(attr: TokenStream, input: TokenStream) -> Result<TokenStream> {
    let ToolGroupArgs { state, tools } = syn::parse2(attr)?;
    let item = syn::parse2::<syn::ItemStruct>(input)?;
    if !item.generics.params.is_empty() || item.generics.where_clause.is_some() {
        return Err(Error::new(
            item.generics.span(),
            "tool groups must not be generic",
        ));
    }
    let mut names = HashSet::new();
    if let Some(path) = tools.iter().find(|path| !names.insert(path_name(path))) {
        return Err(Error::new(
            path.span(),
            format!("duplicate tool name `{}`", path_name(path)),
        ));
    }
    let group = &item.ident;
    let names: Vec<_> = tools.iter().map(path_name).collect();
    let descriptors: Vec<_> = tools.iter().map(descriptor_path).collect();

    Ok(quote! {
        #item

        impl ::tmcp::ToolGroup for #group {
            type State = #state;

            const NAMES: &'static [&'static str] = &[#(#names),*];

            fn schemas() -> Vec<::tmcp::schema::Tool> {
                vec![#(#descriptors::schema()),*]
            }

            fn call<'a>(
                state: Self::State,
                context: &'a ::tmcp::ServerCtx,
                name: &str,
                arguments: Option<::tmcp::Arguments>,
            ) -> ::tmcp::__private::ToolCallFuture<'a> {
                match name {
                    #(#names => #descriptors::call(state, context, arguments),)*
                    _ => {
                        let error = ::tmcp::Error::ToolNotFound(name.to_owned());
                        Box::pin(async move { Err(error) })
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use quote::quote;

    use super::*;

    #[test]
    fn duplicate_tool_names_are_rejected() {
        let error = expand_tool_group(
            quote! { state = State, tools = [first::echo, second::echo] },
            quote! { struct EchoTools; },
        )
        .expect_err("duplicate names must fail");

        assert!(error.to_string().contains("duplicate tool name `echo`"));
    }
}
