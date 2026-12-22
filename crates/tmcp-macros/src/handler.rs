//! The methods of `ServerHandler`, and the macros that forward them:
//! `#[delegate_server_handler]` and the `*_fn` callbacks of `#[mcp_server]`.

use std::collections::HashSet;

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::{
    Error, Expr, FnArg, ImplItem, ImplItemFn, ItemImpl, ItemTrait, Result, ReturnType, Signature,
    Type, spanned::Spanned,
};

/// The methods of `tmcp::ServerHandler` that forward to another handler.
///
/// The trait cannot be read from here, so the signatures are written twice; a
/// test compares the two lists. `handle_request` is absent because it calls
/// the other methods: a forwarded one would bypass those that an impl
/// overrides.
fn methods() -> Vec<Signature> {
    let handler: ItemTrait = syn::parse_quote! {
        trait ServerHandler {
            async fn on_connect(
                &self,
                context: &::tmcp::ServerCtx,
                remote_addr: &str,
            ) -> ::tmcp::Result<()>;
            async fn on_shutdown(&self) -> ::tmcp::Result<()>;
            async fn describe(
                &self,
                context: &::tmcp::ServerCtx,
            ) -> ::tmcp::Result<::tmcp::schema::ServerDescription>;
            async fn list_tools(
                &self,
                context: &::tmcp::ServerCtx,
                cursor: Option<::tmcp::schema::Cursor>,
            ) -> ::tmcp::Result<::tmcp::schema::ListToolsResult>;
            async fn call_tool(
                &self,
                context: &::tmcp::ServerCtx,
                name: String,
                arguments: Option<::tmcp::Arguments>,
            ) -> ::tmcp::Result<::tmcp::schema::CallToolResponse>;
            async fn list_resources(
                &self,
                context: &::tmcp::ServerCtx,
                cursor: Option<::tmcp::schema::Cursor>,
            ) -> ::tmcp::Result<::tmcp::schema::ListResourcesResult>;
            async fn list_resource_templates(
                &self,
                context: &::tmcp::ServerCtx,
                cursor: Option<::tmcp::schema::Cursor>,
            ) -> ::tmcp::Result<::tmcp::schema::ListResourceTemplatesResult>;
            async fn read_resource(
                &self,
                context: &::tmcp::ServerCtx,
                uri: String,
            ) -> ::tmcp::Result<::tmcp::schema::ReadResourceResult>;
            async fn list_prompts(
                &self,
                context: &::tmcp::ServerCtx,
                cursor: Option<::tmcp::schema::Cursor>,
            ) -> ::tmcp::Result<::tmcp::schema::ListPromptsResult>;
            async fn get_prompt(
                &self,
                context: &::tmcp::ServerCtx,
                name: String,
                arguments: Option<::std::collections::HashMap<String, String>>,
            ) -> ::tmcp::Result<::tmcp::schema::GetPromptResult>;
            async fn complete(
                &self,
                context: &::tmcp::ServerCtx,
                reference: ::tmcp::schema::Reference,
                argument: ::tmcp::schema::ArgumentInfo,
                context_info: Option<::tmcp::schema::CompleteContext>,
            ) -> ::tmcp::Result<::tmcp::schema::CompleteResult>;
            async fn get_task(
                &self,
                context: &::tmcp::ServerCtx,
                task_id: String,
            ) -> ::tmcp::Result<::tmcp::schema::Task>;
            async fn update_task(
                &self,
                context: &::tmcp::ServerCtx,
                task_id: String,
                input_responses: ::tmcp::schema::InputResponses,
            ) -> ::tmcp::Result<()>;
            async fn cancel_task(
                &self,
                context: &::tmcp::ServerCtx,
                task_id: String,
            ) -> ::tmcp::Result<()>;
            async fn notification(
                &self,
                context: &::tmcp::ServerCtx,
                notification: ::tmcp::schema::ClientNotification,
            ) -> ::tmcp::Result<()>;
            async fn resource_subscriptions_changed(
                &self,
                context: &::tmcp::ServerCtx,
                uris: &[String],
            ) -> ::tmcp::Result<()>;
            async fn custom_request(
                &self,
                context: &::tmcp::ServerCtx,
                method: &str,
                params: Option<::tmcp::__private::serde_json::Value>,
            ) -> ::tmcp::Result<::tmcp::__private::serde_json::Value>;
            fn custom_request_limit(&self) -> usize;
        }
    };
    handler
        .items
        .into_iter()
        .filter_map(|item| match item {
            syn::TraitItem::Fn(method) => Some(method.sig),
            _ => None,
        })
        .collect()
}

/// Return the signature of the `ServerHandler` method `name`.
fn method(name: &str) -> Signature {
    methods()
        .into_iter()
        .find(|signature| signature.ident == name)
        .expect("the macros name only methods of ServerHandler")
}

/// Build a method with `signature` that calls `target` with its arguments.
fn forward(signature: &Signature, target: &impl ToTokens) -> ImplItemFn {
    let arguments = signature.inputs.iter().filter_map(|input| match input {
        FnArg::Typed(argument) => Some(&argument.pat),
        FnArg::Receiver(_) => None,
    });
    let wait = signature.asyncness.map(|_| quote! { .await });
    syn::parse_quote! {
        #signature {
            #target(#(#arguments),*) #wait
        }
    }
}

/// Add forwarding methods for each `ServerHandler` method that the impl omits.
pub fn expand_delegate(attr: TokenStream, input: TokenStream) -> Result<TokenStream> {
    let delegate = syn::parse2::<Expr>(attr)?;
    let mut impl_block = syn::parse2::<ItemImpl>(input)?;
    let is_handler = impl_block.trait_.as_ref().is_some_and(|(_, path, _)| {
        path.segments
            .last()
            .is_some_and(|segment| segment.ident == "ServerHandler")
    });
    if !is_handler {
        return Err(Error::new(
            impl_block.impl_token.span(),
            "delegate_server_handler requires a ServerHandler impl",
        ));
    }

    let present: HashSet<_> = impl_block
        .items
        .iter()
        .filter_map(|item| match item {
            ImplItem::Fn(method) => Some(method.sig.ident.to_string()),
            _ => None,
        })
        .collect();
    let omitted = methods()
        .into_iter()
        .filter(|signature| !present.contains(&signature.ident.to_string()));
    impl_block.items.extend(omitted.map(|signature| {
        let name = &signature.ident;
        ImplItem::Fn(forward(&signature, &quote! { (#delegate).#name }))
    }));
    Ok(quote! { #impl_block })
}

/// Capability that a callback implies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackCap {
    /// The callback implies no capability.
    None,
    /// The callback implies the resources capability.
    Resources {
        /// Whether the callback also implies resource list-change
        /// notifications.
        list_changed: bool,
    },
    /// The callback implies the Tasks extension.
    Tasks,
}

/// The `*_fn` arguments of `#[mcp_server]`: the argument, the `ServerHandler`
/// method that calls the named function, and the capability it implies.
const CALLBACKS: &[(&str, &str, CallbackCap)] = &[
    ("describe_fn", "describe", CallbackCap::None),
    ("connect_fn", "on_connect", CallbackCap::None),
    ("shutdown_fn", "on_shutdown", CallbackCap::None),
    (
        "resources_fn",
        "list_resources",
        CallbackCap::Resources { list_changed: true },
    ),
    (
        "read_resource_fn",
        "read_resource",
        CallbackCap::Resources {
            list_changed: false,
        },
    ),
    (
        "resource_templates_fn",
        "list_resource_templates",
        CallbackCap::Resources { list_changed: true },
    ),
    ("get_task_fn", "get_task", CallbackCap::Tasks),
    ("update_task_fn", "update_task", CallbackCap::Tasks),
    ("cancel_task_fn", "cancel_task", CallbackCap::Tasks),
];

/// A `*_fn` argument with the function it names.
#[derive(Debug)]
pub struct Callback {
    /// The argument name.
    arg: &'static str,
    /// The `ServerHandler` method that calls the function.
    pub method: &'static str,
    /// The capability that the callback implies.
    pub cap: CallbackCap,
    /// The function that the argument names.
    function: syn::Ident,
}

impl Callback {
    /// Return whether `arg` names a callback argument.
    pub fn is_argument(arg: &syn::Ident) -> bool {
        CALLBACKS.iter().any(|(name, ..)| arg == name)
    }

    /// Bind the argument `arg` to `function`, for an `arg` that names a
    /// callback.
    pub fn new(arg: &syn::Ident, function: syn::Ident) -> Self {
        let (arg, method, cap) = *CALLBACKS
            .iter()
            .find(|(name, ..)| arg == name)
            .expect("callers check the argument name");
        Self {
            arg,
            method,
            cap,
            function,
        }
    }

    /// Check the function in `impl_block`, and build the handler method that
    /// calls it after `prologue`.
    pub fn expand(
        &self,
        impl_block: &ItemImpl,
        prologue: Option<&TokenStream>,
    ) -> Result<TokenStream> {
        let signature = method(self.method);
        let function = &self.function;
        let target = quote! { self.#function };
        let mut forwarded = if self.method == "on_connect" {
            // The function takes the context alone: the remote address is of
            // little use to a server that can run over any transport.
            let expected = syn::parse_quote! {
                async fn on_connect(&self, context: &::tmcp::ServerCtx) -> ::tmcp::Result<()>
            };
            check_callback(impl_block, self.arg, function, &expected)?;
            syn::parse_quote! { #signature { #target(context).await } }
        } else {
            check_callback(impl_block, self.arg, function, &signature)?;
            forward(&signature, &target)
        };
        let body = &forwarded.block.stmts;
        forwarded.block = syn::parse_quote! { { #prologue #(#body)* } };
        Ok(quote! { #forwarded })
    }
}

/// Check the function that resolves the state of delegated tools.
pub fn check_state_fn(impl_block: &ItemImpl, function: &syn::Ident) -> Result<()> {
    let expected = syn::parse_quote! {
        async fn state(&self, arguments: Option<&::tmcp::Arguments>) -> ::tmcp::ToolResult<State>
    };
    check_callback(impl_block, "tool_state_fn", function, &expected)
}

/// Check that `impl_block` has `function` with the parameters and the result
/// of `expected`. An error points at the first part that differs.
fn check_callback(
    impl_block: &ItemImpl,
    arg: &str,
    function: &syn::Ident,
    expected: &Signature,
) -> Result<()> {
    let actual = impl_block
        .items
        .iter()
        .find_map(|item| match item {
            ImplItem::Fn(method) if method.sig.ident == *function => Some(&method.sig),
            _ => None,
        })
        .ok_or_else(|| {
            Error::new(
                function.span(),
                format!("{arg} function '{function}' not found in impl block"),
            )
        })?;
    let Some(span) = difference(actual, expected) else {
        return Ok(());
    };
    let inputs: Vec<_> = expected
        .inputs
        .iter()
        .map(|input| match input {
            FnArg::Receiver(_) => "&self".to_owned(),
            FnArg::Typed(input) => {
                format!("{}: {}", input.pat.to_token_stream(), type_name(&input.ty))
            }
        })
        .collect();
    Err(Error::new(
        span,
        format!(
            "{arg} requires `async fn {function}({}) -> {}`",
            inputs.join(", "),
            result_name(&expected.output)
        ),
    ))
}

/// Return the span of the first part of `actual` that differs from
/// `expected`.
fn difference(actual: &Signature, expected: &Signature) -> Option<Span> {
    if actual.asyncness.is_none() {
        return Some(actual.fn_token.span());
    }
    let same = |actual: &FnArg, expected: &FnArg| match (actual, expected) {
        (FnArg::Receiver(actual), FnArg::Receiver(_)) => {
            actual.reference.is_some() && actual.mutability.is_none()
        }
        (FnArg::Typed(actual), FnArg::Typed(expected)) => {
            type_name(&actual.ty) == type_name(&expected.ty)
        }
        _ => false,
    };
    for (index, input) in actual.inputs.iter().enumerate() {
        if !expected
            .inputs
            .get(index)
            .is_some_and(|expected| same(input, expected))
        {
            return Some(input.span());
        }
    }
    if actual.inputs.len() < expected.inputs.len() {
        return Some(actual.ident.span());
    }
    let (output, expected) = (result_name(&actual.output), result_name(&expected.output));
    let any_state = expected == "ToolResult<State>" && output.starts_with("ToolResult<");
    (output != expected && !any_state).then(|| match &actual.output {
        ReturnType::Default => actual.ident.span(),
        ReturnType::Type(_, ty) => ty.span(),
    })
}

/// Return the name of a type without module paths and lifetimes, as a
/// signature in a message shows it.
fn type_name(ty: &Type) -> String {
    match ty {
        Type::Reference(reference) => {
            let mutability = reference.mutability.map_or("", |_| "mut ");
            format!("&{mutability}{}", type_name(&reference.elem))
        }
        Type::Path(path) => {
            let segment = path.path.segments.last().expect("a path has a segment");
            let arguments = type_arguments(segment);
            if arguments.is_empty() {
                segment.ident.to_string()
            } else {
                format!("{}<{}>", segment.ident, arguments.join(", "))
            }
        }
        other => other.to_token_stream().to_string(),
    }
}

/// Return the names of the type arguments of a path segment.
fn type_arguments(segment: &syn::PathSegment) -> Vec<String> {
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return Vec::new();
    };
    arguments
        .args
        .iter()
        .filter_map(|argument| match argument {
            syn::GenericArgument::Type(ty) => Some(type_name(ty)),
            _ => None,
        })
        .collect()
}

/// Return the name of a result type with its success type only: a function
/// may name the error type.
fn result_name(output: &ReturnType) -> String {
    let ReturnType::Type(_, ty) = output else {
        return "()".to_owned();
    };
    if let Type::Path(path) = ty.as_ref()
        && let Some(segment) = path.path.segments.last()
        && let Some(success) = type_arguments(segment).first()
    {
        return format!("{}<{success}>", segment.ident);
    }
    type_name(ty)
}

#[cfg(test)]
mod tests {
    use std::{env, fs, path::Path};

    use super::*;

    #[test]
    fn each_trait_method_is_forwarded() {
        // This test runs in the workspace, where the crates are side by side.
        let root = env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets the manifest directory");
        let path = Path::new(&root).join("../tmcp/src/connection.rs");
        let source = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let declared: Vec<String> = syn::parse_file(&source)
            .expect("parse the trait source")
            .items
            .into_iter()
            .find_map(|item| match item {
                syn::Item::Trait(item) if item.ident == "ServerHandler" => Some(item.items),
                _ => None,
            })
            .expect("find trait ServerHandler")
            .into_iter()
            .filter_map(|item| match item {
                syn::TraitItem::Fn(method) => Some(method.sig.ident.to_string()),
                _ => None,
            })
            .filter(|name| name != "handle_request")
            .collect();
        let forwarded: Vec<String> = methods()
            .iter()
            .map(|signature| signature.ident.to_string())
            .collect();
        assert_eq!(
            forwarded, declared,
            "`methods` in tmcp-macros must list the methods of ServerHandler in order"
        );
    }

    #[test]
    fn each_callback_names_a_handler_method() {
        for (_, name, _) in CALLBACKS {
            assert_eq!(method(name).ident, name);
        }
    }

    #[test]
    fn a_callback_may_name_its_types_by_any_path() {
        let impl_block: ItemImpl = syn::parse_quote! {
            impl Server {
                async fn docs(
                    &self,
                    _: &'_ tmcp::ServerCtx,
                    at: std::option::Option<schema::Cursor>,
                ) -> std::result::Result<schema::ListResourcesResult, tmcp::Error> {
                    todo!()
                }
            }
        };
        let expected = method("list_resources");
        check_callback(
            &impl_block,
            "resources_fn",
            &syn::parse_quote!(docs),
            &expected,
        )
        .unwrap();
    }

    #[test]
    fn a_wrong_callback_reports_the_signature_it_needs() {
        for wrong in [
            quote! { fn docs(&self, c: &ServerCtx, u: String) -> Result<ReadResourceResult> },
            quote! { async fn docs(&mut self, c: &ServerCtx, u: String) -> Result<ReadResourceResult> },
            quote! { async fn docs(&self, c: ServerCtx, u: String) -> Result<ReadResourceResult> },
            quote! { async fn docs(&self, c: &ServerCtx) -> Result<ReadResourceResult> },
            quote! { async fn docs(&self, c: &ServerCtx, u: String, v: u8) -> Result<ReadResourceResult> },
            quote! { async fn docs(&self, c: &ServerCtx, u: String) -> Result<()> },
            quote! { async fn docs(&self, c: &ServerCtx, u: String) },
        ] {
            let impl_block: ItemImpl = syn::parse_quote! { impl Server { #wrong { todo!() } } };
            let error = check_callback(
                &impl_block,
                "read_resource_fn",
                &syn::parse_quote!(docs),
                &method("read_resource"),
            )
            .expect_err("the signature is wrong");
            assert_eq!(
                error.to_string(),
                "read_resource_fn requires `async fn docs(&self, context: &ServerCtx, \
                 uri: String) -> Result<ReadResourceResult>`",
                "{wrong}"
            );
        }
    }
}
