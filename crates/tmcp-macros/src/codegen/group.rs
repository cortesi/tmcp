//! Expansion of `#[group]` impl blocks, `#[group]` attributes, and
//! `#[derive(Group)]`.

use heck::ToSnakeCase;
use proc_macro2::TokenStream;
use quote::quote;
use syn::{Error, Result, spanned::Spanned};

use crate::{
    codegen::{
        dispatch::{dispatch, register_groups},
        tool::{flat_args_struct, tool_expr},
    },
    model::ServerMacroArgs,
    parse::{extract_doc_comment, parse_group_meta, parse_impl_block},
};

/// Expand a `#[group]` impl block into dispatch and registration logic.
fn expand_group_impl(input: &TokenStream) -> Result<TokenStream> {
    let (impl_block, info) = parse_impl_block(input)?;
    if let Some((_, path, _)) = &impl_block.trait_ {
        return Err(Error::new(
            path.span(),
            "#[group] can only be used on inherent impl blocks",
        ));
    }
    let args_structs = info
        .tools
        .iter()
        .filter_map(|tool| flat_args_struct(tool, &info.struct_name));
    let tools = info.tools.iter().map(|tool| {
        let (definition, always) = (tool_expr(tool, &info.struct_name), tool.attrs.always);
        quote! { (#definition, #always) }
    });
    let groups = register_groups(&info, &quote! { Some(group_name) });
    let dispatch = dispatch(&info, &ServerMacroArgs::default());
    let self_ty = &info.self_ty;
    let (impl_generics, _, where_clause) = info.generics.split_for_impl();

    Ok(quote! {
        #(#args_structs)*
        #impl_block

        impl #impl_generics ::tmcp::__private::GroupDispatch for #self_ty #where_clause {
            fn register_tools(
                &self,
                toolset: &::tmcp::ToolSet,
                group_name: &str,
            ) -> ::tmcp::Result<()> {
                ::tmcp::__private::register_group_tools(
                    toolset,
                    group_name,
                    ::std::vec![#(#tools),*],
                )?;
                #groups
                Ok(())
            }

            fn call_tool<'a>(
                &'a self,
                context: &'a ::tmcp::ServerCtx,
                name: &'a str,
                arguments: Option<::tmcp::Arguments>,
            ) -> ::tmcp::__private::ToolCallFuture<'a> {
                Box::pin(async move { #dispatch })
            }
        }
    })
}

/// Expand the `#[group]` attribute for any supported item shape.
///
/// Impl blocks get dispatch and registration glue. Structs have the attribute
/// arguments re-attached as `#[tmcp_group_meta(...)]` for `#[derive(Group)]`.
/// The enclosing `#[mcp_server]` or `#[group]` impl block consumes the
/// attribute of its factory methods, so a method that arrives here has none.
pub fn expand_group_attribute(attr: &TokenStream, input: &TokenStream) -> Result<TokenStream> {
    if let Ok(item) = syn::parse2::<syn::ItemImpl>(input.clone()) {
        if !attr.is_empty() {
            return Err(Error::new(
                attr.span(),
                "#[group] on impl blocks does not accept arguments",
            ));
        }
        return expand_group_impl(&quote! { #item });
    }
    if let Ok(mut item) = syn::parse2::<syn::DeriveInput>(input.clone()) {
        item.attrs
            .push(syn::parse_quote! { #[tmcp_group_meta(#attr)] });
        return Ok(quote! { #item });
    }
    if let Ok(method) = syn::parse2::<syn::ImplItemFn>(input.clone()) {
        return Err(Error::new(
            method.sig.ident.span(),
            "a #[group] method must be in an impl block with #[mcp_server] or #[group]",
        ));
    }
    Err(Error::new(
        input.span(),
        "#[group] must be applied to an impl block, a struct, or a group factory method",
    ))
}

/// Build the activation/deactivation hook expression for a derived group.
fn activation_hook_expr(method: Option<&syn::Ident>) -> TokenStream {
    match method {
        Some(method) => quote! {
            Some(Box::new({
                let group = self.clone();
                move || {
                    let group = group.clone();
                    Box::pin(async move { group.#method().await })
                }
            }))
        },
        None => quote! { None },
    }
}

/// Expand `#[derive(Group)]` for a group struct.
pub fn expand_derive_group(input: &syn::DeriveInput) -> Result<TokenStream> {
    let ident = &input.ident;
    if !matches!(input.data, syn::Data::Struct(_)) {
        return Err(Error::new(
            ident.span(),
            "Group can only be derived for structs",
        ));
    }
    let meta = parse_group_meta(&input.attrs)?.unwrap_or_default();
    let name = meta
        .name
        .unwrap_or_else(|| ident.to_string().to_snake_case());
    if name.is_empty() || name.contains('.') {
        return Err(Error::new(
            ident.span(),
            "group name must be non-empty and must not contain '.'",
        ));
    }
    let description = meta
        .description
        .unwrap_or_else(|| extract_doc_comment(&input.attrs));
    let show_deactivator = meta.show_deactivator.unwrap_or(true);

    let requires_clone = meta.on_activate.is_some() || meta.on_deactivate.is_some();
    let on_activate = activation_hook_expr(meta.on_activate.as_ref());
    let on_deactivate = activation_hook_expr(meta.on_deactivate.as_ref());

    let mut generics = input.generics.clone();
    if requires_clone {
        let type_generics = {
            let (_, ty_generics, _) = generics.split_for_impl();
            quote! { #ty_generics }
        };
        let where_clause = generics.make_where_clause();
        where_clause.predicates.push(syn::parse_quote!(
            #ident #type_generics: Clone + Send + Sync + 'static
        ));
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

    Ok(quote! {
        impl #impl_generics ::tmcp::Group for #ident #ty_generics #where_clause {
            fn name(&self) -> String {
                #name.to_string()
            }

            fn config(&self) -> ::tmcp::GroupConfig {
                ::tmcp::GroupConfig {
                    name: #name.to_string(),
                    description: #description.to_string(),
                    parent: None,
                    on_activate: #on_activate,
                    on_deactivate: #on_deactivate,
                    show_deactivator: #show_deactivator,
                }
            }
        }
    })
}
