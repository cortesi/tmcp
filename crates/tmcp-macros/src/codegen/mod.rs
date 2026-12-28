//! Code generation for the tmcp macros.
//!
//! All generated code references the host crate through absolute `::tmcp::`
//! paths, and reaches serde/schemars/async-trait through the hidden
//! `::tmcp::__private` re-exports so consumers do not need direct dependencies
//! on those crates. Logic that does not depend on the annotated item is a
//! function of `::tmcp::__private`, not generated code.

mod dispatch;
pub mod group;
pub mod server;
pub mod tool;
pub mod tool_group;

#[cfg(test)]
mod tests {
    use proc_macro2::TokenStream;
    use quote::quote;

    use super::server::expand_mcp_server;

    /// Expand `#[mcp_server(#attr)]` over `input` and return the pretty-parsed
    /// output.
    fn expand(attr: TokenStream, input: &TokenStream) -> String {
        let expanded = expand_mcp_server(attr, input).unwrap();
        // Parsing the expansion as a file proves the output is structurally
        // valid Rust.
        let file = syn::parse2::<syn::File>(expanded.clone()).expect("expansion parses");
        let _ = file;
        expanded.to_string()
    }

    #[test]
    fn test_full_macro_expansion() {
        let input = quote! {
            /// Test server
            impl TestServer {
                #[tool]
                /// Echo back the input
                async fn echo(&self, context: &ServerCtx, params: EchoParams) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }
            }
        };

        let result_str = expand(TokenStream::new(), &input);

        // The original impl block is preserved and a handler impl is generated.
        assert!(result_str.contains("impl TestServer"));
        assert!(result_str.contains(":: tmcp :: ServerHandler for TestServer"));
        // The server name is the snake_case struct name.
        assert!(result_str.contains("\"test_server\""));
    }

    #[test]
    fn test_snake_case_server_names() {
        let test_cases = vec![
            ("TestServer", "test_server"),
            ("MyMCPServer", "my_mcp_server"),
            ("HTTPServer", "http_server"),
            ("MyHTTPAPIServer", "my_httpapi_server"),
        ];

        for (struct_name, expected_snake_case) in test_cases {
            let struct_ident = syn::Ident::new(struct_name, proc_macro2::Span::call_site());
            let input = quote! {
                impl #struct_ident {
                    #[tool]
                    async fn echo(&self, context: &ServerCtx, params: EchoParams) -> Result<schema::CallToolResult> {
                        Ok(schema::CallToolResult::new())
                    }
                }
            };

            let result_str = expand(TokenStream::new(), &input);
            let expected = format!("\"{expected_snake_case}\"");
            assert!(
                result_str.contains(&expected),
                "Expected server name '{expected_snake_case}' for struct '{struct_name}'"
            );
        }
    }

    #[test]
    fn test_list_tools_memoized_unless_schema_mentions_generics() {
        let plain = quote! {
            impl TestServer {
                #[tool]
                async fn echo(&self, params: EchoParams) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }
            }
        };
        assert!(expand(TokenStream::new(), &plain).contains("LazyLock"));

        // The params schema references the impl generic, so the tool list
        // cannot be hoisted into a static.
        let generic = quote! {
            impl<T: Send + Sync + 'static> GenericServer<T> {
                #[tool]
                async fn echo(&self, params: Wrapper<T>) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }
            }
        };
        assert!(!expand(TokenStream::new(), &generic).contains("LazyLock"));
    }

    #[test]
    fn test_generic_impl_rejects_generic_flat_params() {
        let input = quote! {
            impl<T: Send + Sync + 'static> GenericServer<T> {
                #[tool]
                async fn echo(&self, a: T, b: i32) -> Result<schema::CallToolResult> {
                    Ok(schema::CallToolResult::new())
                }
            }
        };

        let err = expand_mcp_server(TokenStream::new(), &input).unwrap_err();
        assert!(
            err.to_string()
                .contains("flat tool parameters cannot use the impl block's generic parameters")
        );
    }

    #[test]
    fn test_no_tools_error() {
        let input = quote! {
            impl TestServer {
                async fn helper(&self) -> String {
                    "helper".to_string()
                }
            }
        };

        let result = expand_mcp_server(TokenStream::new(), &input);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains(
            "No tool methods, delegated tools, tool groups, or resource callbacks found"
        ));
    }

    #[test]
    fn test_missing_resource_callback_error() {
        let input = quote! {
            impl TestServer {
                async fn helper(&self) -> Result<()> {
                    Ok(())
                }
            }
        };

        let result = expand_mcp_server(quote! { resources_fn = docs }, &input);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("resources_fn function 'docs' not found")
        );
    }

    #[test]
    fn test_duplicate_forwarder_argument_rejected() {
        let input = quote! {
            impl TestServer {
                async fn docs(
                    &self,
                    context: &ServerCtx,
                    cursor: Option<schema::Cursor>,
                ) -> Result<schema::ListResourcesResult> {
                    unimplemented!()
                }
            }
        };

        let result = expand_mcp_server(quote! { resources_fn = docs, resources_fn = docs }, &input);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("duplicate argument: resources_fn")
        );
    }

    #[test]
    fn each_argument_is_accepted_once() {
        for (name, value) in [
            ("name", quote! { "a" }),
            ("toolset", quote! { tools }),
            ("tools", quote! { [a] }),
            ("describe_fn", quote! { a }),
            ("tool_state_param", quote! { (a: String, "A.") }),
        ] {
            let ident = quote::format_ident!("{name}");
            let error = expand_mcp_server(
                quote! { #ident = #value, #ident = #value },
                &quote! { impl TestServer {} },
            )
            .unwrap_err();
            assert_eq!(error.to_string(), format!("duplicate argument: {name}"));
        }
    }

    #[test]
    fn test_duplicate_delegated_tool_name_rejected() {
        let input = quote! {
            impl TestServer {
                async fn state(
                    &self,
                    arguments: Option<&Arguments>,
                ) -> ToolResult<String> {
                    unimplemented!()
                }

                #[tool]
                async fn echo(&self) -> ToolResult<()> {
                    Ok(())
                }
            }
        };

        for (tools, name) in [
            (quote! { [concern::echo] }, "echo"),
            (quote! { [concern::list, other::list] }, "list"),
        ] {
            let error = expand_mcp_server(quote! { tools = #tools, tool_state_fn = state }, &input)
                .unwrap_err();
            assert_eq!(error.to_string(), format!("duplicate tool name `{name}`"));
        }
    }

    #[test]
    fn test_forwarder_expansion_generates_trait_methods() {
        let input = quote! {
            /// Test server
            impl TestServer {
                async fn docs(
                    &self,
                    context: &ServerCtx,
                    cursor: Option<schema::Cursor>,
                ) -> Result<schema::ListResourcesResult> {
                    unimplemented!()
                }

                async fn doc(
                    &self,
                    context: &ServerCtx,
                    uri: String,
                ) -> Result<schema::ReadResourceResult> {
                    unimplemented!()
                }

                async fn shutdown(&self) -> Result<()> {
                    Ok(())
                }
            }
        };

        let attrs = quote! {
            resources_fn = docs,
            read_resource_fn = doc,
            shutdown_fn = shutdown
        };
        let result_str = expand(attrs, &input);

        assert!(result_str.contains("async fn list_resources"));
        assert!(result_str.contains("async fn read_resource"));
        assert!(result_str.contains("async fn on_shutdown"));
        assert!(result_str.contains("with_resources"));
        assert!(!result_str.contains("with_tools"));
    }
}
