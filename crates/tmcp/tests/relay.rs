//! A relay: one process that serves a downstream client and is the client
//! of an upstream server, in each pair of eras.

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::json;
    use tmcp::{
        Arguments, Client, Error, Result, Server, ServerCtx, ServerHandle, ServerHandler,
        schema::{
            CallToolResponse, CallToolResult, Cursor, Era, ListToolsResult, ProtocolVersion,
            ServerDescription, SupportedProtocolVersions, Tool, ToolSchema,
        },
        testutils::make_duplex_pair,
    };

    /// The upstream server: one tool that reports the era of its request.
    struct Upstream;

    #[async_trait]
    impl ServerHandler for Upstream {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("upstream").with_tools(None))
        }

        async fn list_tools(
            &self,
            _ctx: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListToolsResult> {
            Ok(ListToolsResult::new().with_tools(vec![Tool::new("era", ToolSchema::default())]))
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            if name != "era" {
                return Err(Error::ToolNotFound(name));
            }
            Ok(CallToolResponse::result(
                CallToolResult::new().with_text_content(format!("upstream {:?}", ctx.era())),
            ))
        }
    }

    /// The relay: it forwards the tools of its upstream client.
    struct Relay {
        /// The client of the upstream server.
        upstream: Arc<Client>,
    }

    #[async_trait]
    impl ServerHandler for Relay {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("relay").with_tools(None))
        }

        async fn list_tools(
            &self,
            _ctx: &ServerCtx,
            cursor: Option<Cursor>,
        ) -> Result<ListToolsResult> {
            self.upstream.list_tools(cursor).await
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            let result = self
                .upstream
                .call_tool(name, arguments.unwrap_or_default())
                .await?;
            let upstream = result.text().unwrap_or_default().to_owned();
            Ok(CallToolResponse::result(
                CallToolResult::new()
                    .with_text_content(format!("relay {:?}, {upstream}", ctx.era())),
            ))
        }
    }

    /// Return the version set of an era.
    fn versions(era: Era) -> SupportedProtocolVersions {
        match era {
            Era::Modern => SupportedProtocolVersions::new([ProtocolVersion::V2026_07_28]).unwrap(),
            Era::Legacy => SupportedProtocolVersions::legacy_only(),
        }
    }

    /// Return a dual-era version set.
    fn dual() -> SupportedProtocolVersions {
        SupportedProtocolVersions::new([ProtocolVersion::V2026_07_28, ProtocolVersion::V2025_11_25])
            .unwrap()
    }

    /// Connect a client of `versions` to a server, and return both.
    async fn connect(
        server: Server,
        versions: SupportedProtocolVersions,
    ) -> (Client, ServerHandle) {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let handle = ServerHandle::from_stream(server, server_reader, server_writer)
            .await
            .expect("start server");
        let mut client = Client::new("relay-test", "1.0.0").with_protocol_versions(versions);
        client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("connect");
        (client, handle)
    }

    #[tokio::test]
    async fn a_dual_era_relay_bridges_each_pair_of_eras() {
        for downstream in [Era::Modern, Era::Legacy] {
            for upstream in [Era::Modern, Era::Legacy] {
                // The relay is dual era on both sides; its peers are not.
                let (upstream_client, _upstream) = connect(
                    Server::new(|| Upstream).with_protocol_versions(versions(upstream)),
                    dual(),
                )
                .await;
                assert_eq!(upstream_client.era(), Some(upstream));
                let upstream_client = Arc::new(upstream_client);
                let relay = Server::new(move || Relay {
                    upstream: Arc::clone(&upstream_client),
                })
                .with_protocol_versions(dual());
                let (client, _relay) = connect(relay, versions(downstream)).await;
                assert_eq!(client.era(), Some(downstream));

                let tools = client.list_tools(None).await.expect("list tools");
                assert_eq!(tools.tools[0].name, "era");
                let result = client.call_tool("era", json!({})).await.expect("call");
                assert_eq!(
                    result.text(),
                    Some(format!("relay {downstream:?}, upstream {upstream:?}").as_str())
                );
            }
        }
    }
}
