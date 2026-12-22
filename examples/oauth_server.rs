//! An MCP server over HTTP that needs a bearer token.
//!
//! The application checks the tokens with a `TokenValidator` of its own. For
//! JWTs of an identity provider, use `JwtValidator`.
//!
//! Try it:
//!   cargo run --example oauth_server
//!   curl -i -X POST http://127.0.0.1:8080/mcp        # 401 with a challenge
//!   curl http://127.0.0.1:8080/.well-known/oauth-protected-resource/mcp
//!   cargo run --example basic_client -- http \
//!     --url http://127.0.0.1:8080/mcp --token demo-token

use std::{result::Result as StdResult, sync::Arc};

use async_trait::async_trait;
use tmcp::{Error, Result, Server, ServerCtx, ToolResult, mcp_server, schema::CallToolResult};
use tmcp_http::{
    ServerHttpExt,
    auth::server::{AuthConfig, AuthError, AuthInfo, TokenValidator},
};
use tracing_subscriber::fmt;

// snips-start: server
/// Checks the tokens of the application.
struct Sessions;

#[async_trait]
impl TokenValidator for Sessions {
    async fn validate(&self, token: &str) -> StdResult<AuthInfo, AuthError> {
        // Look the token up in a database here.
        if token != "demo-token" {
            return Err(AuthError::Invalid);
        }
        Ok(AuthInfo {
            subject: "ada@example.com".to_owned(),
            scopes: ["notes".to_owned()].into(),
            audiences: Vec::new(),
            extra: serde_json::Value::Null,
        })
    }
}

/// A server that knows its user.
struct AppServer;

#[mcp_server]
impl AppServer {
    /// Return the name of the user.
    #[tool(read_only)]
    async fn whoami(&self, ctx: &ServerCtx) -> ToolResult<CallToolResult> {
        let user = ctx
            .extensions()
            .get::<AuthInfo>()
            .ok_or_else(|| Error::InternalError("no authorization".into()))?;
        Ok(CallToolResult::new().with_text_content(user.subject.clone()))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    fmt::init();

    // The public URL of the server goes into its metadata and its challenges.
    let auth = AuthConfig::new("http://127.0.0.1:8080", Arc::new(Sessions)).with_scopes(["notes"]);
    let handle = Server::new(|| AppServer)
        .http()
        .with_endpoint_path("/mcp")
        .with_auth(&auth)
        .serve("127.0.0.1:8080")
        .await?;
    handle.join().await
}
// snips-end: server
