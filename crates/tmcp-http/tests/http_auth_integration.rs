//! HTTP auth integration tests.

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    use async_trait::async_trait;
    use axum::{
        Router,
        extract::Request,
        middleware::{Next, from_fn},
        routing::get,
    };
    use jsonwebtoken::{
        Algorithm, EncodingKey, Header, encode,
        jwk::{Jwk, JwkSet, KeyAlgorithm},
    };
    use reqwest::Client as HttpClient;
    use serde_json::{Value, json};
    use tmcp::{Arguments, Result, Server, ServerCtx, ServerHandler, schema::*};
    use tmcp_http::{
        ServerHttpExt,
        auth::server::{AuthConfig, AuthInfo, JwtValidator},
    };
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use tracing_subscriber::fmt;

    struct AuthenticatedConnection;

    #[async_trait]
    impl ServerHandler for AuthenticatedConnection {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("oauth-server")
                .with_version("0.1.0")
                .with_capabilities(ServerCapabilities::default().with_tools()))
        }

        async fn list_tools(
            &self,
            _context: &ServerCtx,
            _cursor: Option<Cursor>,
        ) -> Result<ListToolsResult> {
            Ok(ListToolsResult::default().with_tool(
                Tool::new("whoami", ToolSchema::default()).with_description("Return auth info"),
            ))
        }

        async fn call_tool(
            &self,
            context: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            if name != "whoami" {
                return Err(tmcp::Error::ToolNotFound(name));
            }

            let auth = context.extensions().get::<AuthInfo>().unwrap();
            let mut scopes = auth.scopes.iter().cloned().collect::<Vec<_>>();
            scopes.sort();

            Ok(CallToolResponse::Result(
                CallToolResult::new().with_text_content(format!(
                    "subject={};audiences={};scopes={}",
                    auth.subject,
                    auth.audiences.join(","),
                    scopes.join(","),
                )),
            ))
        }
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    const TEST_RSA_PEM: &str = include_str!("test_data/rsa_test_key.pem");

    fn signing_key(kid: &str) -> (EncodingKey, JwkSet) {
        let encoding_key = EncodingKey::from_rsa_pem(TEST_RSA_PEM.as_bytes()).unwrap();
        let mut jwk = Jwk::from_encoding_key(&encoding_key, Algorithm::RS256).unwrap();
        jwk.common.key_id = Some(kid.to_string());
        jwk.common.key_algorithm = Some(KeyAlgorithm::RS256);
        (encoding_key, JwkSet { keys: vec![jwk] })
    }

    fn token(key: &EncodingKey, kid: &str, exp: u64) -> String {
        token_for_subject(key, kid, exp, "user-123")
    }

    fn token_for_subject(key: &EncodingKey, kid: &str, exp: u64, subject: &str) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_string());
        encode(
            &header,
            &json!({
                "sub": subject,
                "iss": "https://issuer.example.com",
                "aud": ["tmcp"],
                "exp": exp,
                "scope": "resources:read tools:call",
            }),
            key,
        )
        .unwrap()
    }

    fn initialize_payload() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {
                    "name": "auth-test-client",
                    "version": "0.1.0"
                }
            }
        })
    }

    fn call_tool_payload() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "whoami"
            }
        })
    }

    #[tokio::test]
    async fn test_http_auth_flow() {
        fmt::try_init().ok();

        let (encoding_key, jwk_set) = signing_key("kid-1");
        let validator = Arc::new(JwtValidator::from_jwk_set(
            "https://issuer.example.com",
            ["tmcp"],
            jwk_set,
        ));
        let server_handle = Server::new(|| AuthenticatedConnection)
            .http()
            .with_endpoint_path("/mcp")
            .with_auth(
                &AuthConfig::new("https://example.com", validator)
                    .with_scopes(["resources:read", "tools:call"]),
            )
            .serve("127.0.0.1:0")
            .await
            .unwrap();

        let base_url = format!("http://{}", server_handle.bound_addr.as_ref().unwrap());
        let client = HttpClient::new();

        // Unauthenticated → 401 with absolute resource_metadata URI.
        let no_auth = client
            .post(format!("{base_url}/mcp"))
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&initialize_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(no_auth.status(), reqwest::StatusCode::UNAUTHORIZED);
        let challenge = no_auth.headers()["www-authenticate"].to_str().unwrap();
        assert!(
            challenge.contains(
                "resource_metadata=\"https://example.com/.well-known/oauth-protected-resource/mcp\""
            ),
            "expected absolute resource_metadata URL, got: {challenge}"
        );
        assert!(!challenge.contains("error="));
        assert!(
            challenge.contains("scope=\"resources:read tools:call\""),
            "expected the scopes of the server, got: {challenge}"
        );

        // Valid token → successful initialize + tool call.
        let valid_token = token(&encoding_key, "kid-1", now() + 300);
        let init = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&valid_token)
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&initialize_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(init.status(), reqwest::StatusCode::OK);
        let session_id = init.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_string();

        let call = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&valid_token)
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .json(&call_tool_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(call.status(), reqwest::StatusCode::OK);
        let body = call.json::<Value>().await.unwrap();
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text,
            "subject=user-123;audiences=tmcp;scopes=resources:read,tools:call"
        );

        // Expired token (beyond the clock-skew leeway) → 401 with invalid_token
        // error.
        let expired = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token(&encoding_key, "kid-1", now() - 300))
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&initialize_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(expired.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert!(
            expired.headers()["www-authenticate"]
                .to_str()
                .unwrap()
                .contains("error=\"invalid_token\"")
        );

        // SSE stream with valid token.
        let sse = client
            .get(format!("{base_url}/mcp"))
            .bearer_auth(&valid_token)
            .header("Accept", "text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .send()
            .await
            .unwrap();
        assert_eq!(sse.status(), reqwest::StatusCode::OK);
        assert!(
            sse.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );

        // SSE without auth → 401 with absolute resource_metadata URI.
        let sse_missing_auth = client
            .get(format!("{base_url}/mcp"))
            .header("Accept", "text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .send()
            .await
            .unwrap();
        assert_eq!(sse_missing_auth.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert!(
            sse_missing_auth.headers()["www-authenticate"]
                .to_str()
                .unwrap()
                .contains("resource_metadata=\"https://example.com/.well-known/oauth-protected-resource/mcp\"")
        );

        // Protected resource metadata reflects configured base URL.
        let prm = client
            .get(format!(
                "{base_url}/.well-known/oauth-protected-resource/mcp"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(prm.status(), reqwest::StatusCode::OK);
        let prm_body = prm.json::<Value>().await.unwrap();
        assert_eq!(prm_body["resource"], "https://example.com/mcp");
        assert_eq!(
            prm_body["authorization_servers"],
            json!(["https://example.com"])
        );

        server_handle.stop().await.unwrap();
    }

    #[tokio::test]
    async fn test_embedded_http_auth_flow() {
        fmt::try_init().ok();

        let (encoding_key, jwk_set) = signing_key("kid-embed");
        let validator = Arc::new(JwtValidator::from_jwk_set(
            "https://issuer.example.com",
            ["tmcp"],
            jwk_set,
        ));
        let embedded = Server::new(|| AuthenticatedConnection)
            .http()
            .with_endpoint_path("/mcp")
            .with_auth(&AuthConfig::new("https://example.com", validator))
            .into_router();
        let tmcp_http::EmbeddedHttpServer { router, handle } = embedded;

        let shutdown = CancellationToken::new();
        let shutdown_task = shutdown.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .merge(router);
        let server_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    shutdown_task.cancelled().await;
                })
                .await
                .unwrap();
        });

        let base_url = format!("http://{addr}");
        let client = HttpClient::new();
        let valid_token = token(&encoding_key, "kid-embed", now() + 300);

        let health = client
            .get(format!("{base_url}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);

        let init = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&valid_token)
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&initialize_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(init.status(), reqwest::StatusCode::OK);
        let session_id = init.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_string();

        let call = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&valid_token)
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .json(&call_tool_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(call.status(), reqwest::StatusCode::OK);

        let prm = client
            .get(format!(
                "{base_url}/.well-known/oauth-protected-resource/mcp"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(prm.status(), reqwest::StatusCode::OK);

        shutdown.cancel();
        server_task.await.unwrap();
        handle.stop().await.unwrap();
    }

    #[tokio::test]
    async fn authorization_does_not_depend_on_the_order_of_the_builder_calls() {
        /// Answer with the subject that the authorization found.
        async fn subject(request: Request, _next: Next) -> String {
            let info = request.extensions().get::<AuthInfo>();
            info.map_or_else(String::new, |info| info.subject.clone())
        }

        let (encoding_key, jwk_set) = signing_key("kid-1");
        let validator = Arc::new(JwtValidator::from_jwk_set(
            "https://issuer.example.com",
            ["tmcp"],
            jwk_set,
        ));
        let config = AuthConfig::new("https://example.com", validator);
        let builder = || Server::new(|| AuthenticatedConnection).http();
        let middleware = |router: Router| router.layer(from_fn(subject));
        for builder in [
            builder()
                .with_auth(&config)
                .with_middleware(middleware)
                .with_endpoint_path("/mcp"),
            builder()
                .with_endpoint_path("/mcp")
                .with_middleware(middleware)
                .with_auth(&config),
        ] {
            let server = builder.serve("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", server.bound_addr.as_ref().unwrap());
            let client = HttpClient::new();
            let endpoint = client.post(format!("{base}/mcp"));
            let refused = endpoint.try_clone().unwrap().send().await.unwrap();
            assert_eq!(refused.status(), reqwest::StatusCode::UNAUTHORIZED);
            let challenge = refused.headers()["www-authenticate"].to_str().unwrap();
            let metadata = "/.well-known/oauth-protected-resource/mcp";
            assert!(challenge.contains(metadata), "{challenge}");

            let token = token(&encoding_key, "kid-1", now() + 300);
            let accepted = endpoint.bearer_auth(token).send().await.unwrap();
            assert_eq!(accepted.text().await.unwrap(), "user-123");

            let metadata = client
                .get(format!("{base}{metadata}"))
                .send()
                .await
                .unwrap();
            let metadata: Value = metadata.json().await.unwrap();
            assert_eq!(metadata["resource"], "https://example.com/mcp");
            server.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn test_session_subject_binding() {
        fmt::try_init().ok();

        let (encoding_key, jwk_set) = signing_key("kid-bind");
        let validator = Arc::new(JwtValidator::from_jwk_set(
            "https://issuer.example.com",
            ["tmcp"],
            jwk_set,
        ));
        let server_handle = Server::new(|| AuthenticatedConnection)
            .http()
            .with_endpoint_path("/mcp")
            .with_auth(&AuthConfig::new("https://example.com", validator))
            .serve("127.0.0.1:0")
            .await
            .unwrap();

        let base_url = format!("http://{}", server_handle.bound_addr.as_ref().unwrap());
        let client = HttpClient::new();
        let alice_token = token_for_subject(&encoding_key, "kid-bind", now() + 300, "alice");
        let bob_token = token_for_subject(&encoding_key, "kid-bind", now() + 300, "bob");

        // Alice initializes a session.
        let init = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&alice_token)
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&initialize_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(init.status(), reqwest::StatusCode::OK);
        let session_id = init.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_string();

        // Bob cannot POST to Alice's session.
        let bob_call = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&bob_token)
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .json(&call_tool_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(bob_call.status(), reqwest::StatusCode::FORBIDDEN);

        // Bob cannot open the session's SSE stream.
        let bob_sse = client
            .get(format!("{base_url}/mcp"))
            .bearer_auth(&bob_token)
            .header("Accept", "text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .send()
            .await
            .unwrap();
        assert_eq!(bob_sse.status(), reqwest::StatusCode::FORBIDDEN);

        // Bob cannot delete Alice's session.
        let bob_delete = client
            .delete(format!("{base_url}/mcp"))
            .bearer_auth(&bob_token)
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .send()
            .await
            .unwrap();
        assert_eq!(bob_delete.status(), reqwest::StatusCode::FORBIDDEN);

        // Alice can still use her session.
        let alice_call = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&alice_token)
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .json(&call_tool_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(alice_call.status(), reqwest::StatusCode::OK);

        // ... and delete it.
        let alice_delete = client
            .delete(format!("{base_url}/mcp"))
            .bearer_auth(&alice_token)
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Mcp-Session-Id", &session_id)
            .send()
            .await
            .unwrap();
        assert_eq!(alice_delete.status(), reqwest::StatusCode::NO_CONTENT);

        server_handle.stop().await.unwrap();
    }
}
