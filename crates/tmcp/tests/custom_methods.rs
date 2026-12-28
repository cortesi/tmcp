//! Custom requests from client to server, in both eras.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use tmcp::{
        Client, CustomRequest, Error, Result, Server, ServerCtx, ServerHandle, ServerHandler,
        schema::{Era, ServerDescription, SupportedProtocolVersions},
        testutils::make_duplex_pair,
    };
    use tokio::sync::mpsc;

    /// The extension that the server declares for its custom methods.
    const EXTENSION: &str = "dev.tmcp-test/custom";

    /// A server that answers custom methods in the `test/` namespace.
    struct CustomServer {
        /// Where `test/wait` reports how it ended.
        events: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl ServerHandler for CustomServer {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("custom-server").with_extension(EXTENSION, json!({})))
        }

        async fn custom_request(
            &self,
            ctx: &ServerCtx,
            method: &str,
            params: Option<Value>,
        ) -> Result<Value> {
            match method {
                "test/echo" => Ok(json!({
                    "params": params,
                    "era": format!("{:?}", ctx.era()),
                })),
                "test/wait" => {
                    drop(self.events.send("started".to_owned()));
                    ctx.cancelled().await;
                    drop(self.events.send("cancelled".to_owned()));
                    Ok(json!({}))
                }
                "test/big" => Ok(json!({"data": "x".repeat(4096)})),
                other => Err(Error::MethodNotFound(other.to_owned())),
            }
        }

        fn custom_request_limit(&self) -> usize {
            1024
        }
    }

    /// Connect a client of `versions` to a dual-era custom server.
    async fn connect(
        versions: SupportedProtocolVersions,
    ) -> (Client, ServerHandle, mpsc::UnboundedReceiver<String>) {
        let (server_reader, server_writer, client_reader, client_writer) = make_duplex_pair();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let server = ServerHandle::from_stream(
            Server::new(move || CustomServer {
                events: events_tx.clone(),
            }),
            server_reader,
            server_writer,
        )
        .await
        .expect("start server");
        let mut client = Client::new("custom-client", "1.0.0").with_protocol_versions(versions);
        let description = client
            .connect_stream(client_reader, client_writer)
            .await
            .expect("init");
        assert!(description.supports_extension(EXTENSION));
        (client, server, events_rx)
    }

    #[tokio::test]
    async fn custom_methods_reach_the_server_in_both_eras() {
        for (versions, era) in [
            (SupportedProtocolVersions::default(), Era::Modern),
            (SupportedProtocolVersions::legacy_only(), Era::Legacy),
        ] {
            let (client, _server, _events) = connect(versions).await;
            let request = CustomRequest::new("test/echo", json!({"n": 1})).unwrap();
            let answer: Value = client.send_request(request).await.expect("echo");
            assert_eq!(answer["era"], format!("{era:?}"));
            assert_eq!(answer["params"]["n"], 1);

            let unknown = CustomRequest::new("test/unknown", ()).unwrap();
            let error = client.send_request::<Value>(unknown).await.unwrap_err();
            assert!(matches!(error, Error::MethodNotFound(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn a_method_param_reaches_a_custom_method_in_both_eras() {
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let (client, _server, _events) = connect(versions).await;
            let params = json!({"method": "tools/list", "n": 1});
            let request = CustomRequest::new("test/echo", &params).unwrap();
            let mut answer: Value = client.send_request(request).await.expect("echo");
            // The protocol fields of a modern request are no params of the
            // sender.
            answer["params"].as_object_mut().unwrap().remove("_meta");
            assert_eq!(answer["params"], params);
        }
    }

    #[tokio::test]
    async fn modern_custom_requests_carry_the_protocol_meta() {
        let (client, _server, _events) = connect(SupportedProtocolVersions::default()).await;
        let request = CustomRequest::new("test/echo", ()).unwrap();
        let answer: Value = client.send_request(request).await.expect("echo");
        assert_eq!(
            answer["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
    }

    #[tokio::test]
    async fn payload_limits_apply_on_both_sides() {
        let (client, _server, _events) = connect(SupportedProtocolVersions::default()).await;
        let big = CustomRequest::new("test/echo", json!({"data": "y".repeat(2048)})).unwrap();
        let error = client.send_request::<Value>(big).await.unwrap_err();
        assert!(matches!(error, Error::InvalidParams(_)), "{error:?}");

        let small_result = CustomRequest::new("test/big", ())
            .unwrap()
            .with_payload_limit(1024);
        let error = client
            .send_request::<Value>(small_result)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::PayloadTooLarge { .. }), "{error:?}");
    }

    #[test]
    fn standard_methods_are_not_custom() {
        assert!(matches!(
            CustomRequest::new("tools/call", ()),
            Err(Error::InvalidRequest(_))
        ));
        assert!(matches!(
            CustomRequest::new("server/discover", ()),
            Err(Error::InvalidRequest(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_cancels_the_request_on_the_server() {
        let (client, _server, mut events) = connect(SupportedProtocolVersions::default()).await;
        let request = CustomRequest::new("test/wait", ())
            .unwrap()
            .with_timeout(Duration::from_secs(2));
        let error = client.send_request::<Value>(request).await.unwrap_err();
        assert!(matches!(error, Error::Timeout { .. }), "{error:?}");
        assert_eq!(events.recv().await.as_deref(), Some("started"));
        assert_eq!(events.recv().await.as_deref(), Some("cancelled"));
    }

    #[tokio::test]
    async fn dropping_the_request_cancels_it_on_the_server() {
        let (client, _server, mut events) = connect(SupportedProtocolVersions::default()).await;
        let request = CustomRequest::new("test/wait", ())
            .unwrap()
            .without_timeout();
        // A boxed future, so that `drop` drops the request itself.
        let mut send = Box::pin(client.send_request::<Value>(request));
        tokio::select! {
            result = &mut send => panic!("the server answered: {result:?}"),
            started = events.recv() => assert_eq!(started.as_deref(), Some("started")),
        }
        drop(send);
        assert_eq!(events.recv().await.as_deref(), Some("cancelled"));
    }
}
