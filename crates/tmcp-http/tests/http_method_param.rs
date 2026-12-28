//! A param with the name `method` over HTTP: the `Mcp-Method` header mirrors
//! the method of the envelope, and that method runs.

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use reqwest::Client as HttpClient;
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Error, Result, Server, ServerCtx, ServerHandler,
        schema::{CallToolResponse, Cursor, ListToolsResult, ServerDescription, Tool, ToolSchema},
    };
    use tmcp_http::ServerHttpExt;

    /// A server that lists one tool and refuses to call it.
    struct ListOnly;

    #[async_trait]
    impl ServerHandler for ListOnly {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("list-only").with_tools())
        }

        async fn list_tools(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListToolsResult> {
            Ok(ListToolsResult::new().with_tool(Tool::new("echo", ToolSchema::default())))
        }

        async fn call_tool(
            &self,
            _ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            Err(Error::InternalError(format!("{name} was called")))
        }
    }

    #[tokio::test]
    async fn a_method_param_does_not_select_the_method_behind_the_header() {
        let server = Server::new(|| ListOnly)
            .serve_http("127.0.0.1:0")
            .await
            .expect("serve");
        let url = format!("http://{}", server.bound_addr.as_ref().expect("an address"));
        let response = HttpClient::new()
            .post(url)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", "tools/list")
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": {"method": "tools/call", "name": "echo", "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }}
            }))
            .send()
            .await
            .expect("post");
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.expect("a JSON body");
        assert_eq!(body["result"]["tools"][0]["name"], "echo", "{body}");
    }
}
