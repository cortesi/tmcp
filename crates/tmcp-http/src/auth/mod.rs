//! # OAuth Authentication Module for MCP
//!
//! This module provides OAuth support for both sides of MCP over HTTP:
//! - client-side OAuth 2.0/OAuth 2.1 flows for connecting to protected MCP
//!   servers
//! - server-side OAuth 2.1 resource-server support for protecting tmcp HTTP
//!   servers
//!
//! Together these components implement the authorization requirements from the
//! MCP specification.
//!
//! ## Features
//!
//! ### OAuth 2.0 Authorization Code Flow with PKCE
//! - Full implementation of the authorization code flow with PKCE (Proof Key
//!   for Code Exchange)
//! - Automatic PKCE challenge generation and verification
//! - CSRF protection via state parameter
//! - Issuer validation of the authorization response (RFC 9207): the flow
//!   records the issuer from the validated server metadata, and
//!   `OAuth2Client::exchange_code` checks the response's `iss` against it, by
//!   exact string comparison, before the code leaves the client
//! - Secure token storage and management
//!
//! ### MCP-Specific Requirements
//! - **Resource Parameter**: All authorization requests include the `resource`
//!   parameter for audience-bound tokens as required by MCP
//! - **Short-lived Tokens**: Support for token refresh to handle short-lived
//!   access tokens
//! - **Audience Binding**: Tokens are bound to specific MCP server endpoints
//! - **Issuer Binding**: Credentials belong to the authorization server that
//!   issued them. Key stored credentials by `OAuth2Config::issuer`, and
//!   register again when the authorization server changes: a client refuses a
//!   token of another issuer
//!
//! ### Dynamic Client Registration (RFC7591)
//!
//! MCP deprecates dynamic registration in favor of Client ID Metadata
//! Documents: a client that can publish one, at an HTTPS URL that is also its
//! client ID, uses it when the server metadata sets
//! `client_id_metadata_document_supported`, and registers only otherwise.
//! - Automatic client registration with OAuth providers
//! - An `application_type` from the redirect URIs (`native` for loopback, `web`
//!   otherwise), for OpenID Connect servers
//! - OAuth metadata discovery via `.well-known` endpoints
//! - Support for protected registration endpoints
//! - Fallback mechanisms for manual registration
//!
//! ### Discovery
//! - Protected resource metadata discovery (RFC 9728) with `WWW-Authenticate`
//!   handling
//! - Authorization server discovery via RFC 8414 and OpenID Connect Discovery
//! - Client ID metadata documents for HTTPS client identifiers
//!
//! ### Server-Side Resource Protection
//! - Bearer-token auth middleware for tmcp HTTP servers
//! - Protected Resource Metadata (RFC 9728) serving for public discovery
//! - Request-scoped `AuthInfo` propagation into `ServerCtx`
//! - Pluggable token validation via `TokenValidator`
//! - Built-in JWT/JWKS validation via `server::JwtValidator`
//!
//! ### Browser-based Authentication Flow
//! - Built-in OAuth callback server for handling browser redirects
//! - Automatic browser opening for user authorization
//! - Clean success page displayed after authorization
//! - Configurable callback port
//!
//! ### Token Management
//! - Automatic token refresh when tokens expire
//! - Thread-safe token storage using `Arc<RwLock<_>>`
//! - Seamless integration with HTTP transport for automatic token injection
//! - Optional shared `TokenStore` so several `OAuth2Client` instances, in this
//!   process or others, can coordinate refreshes of one stored credential
//!   instead of racing to rotate it independently
//! - Configurable timeout bounding each token-endpoint refresh request, set
//!   with `OAuth2Client::with_refresh_timeout`
//!
//! ## Usage Examples
//!
//! ### Basic OAuth Flow
//! ```no_run
//! use tmcp::auth::{OAuth2CallbackServer, OAuth2Client, OAuth2Config};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Configure OAuth client
//!     let config = OAuth2Config {
//!         client_id: "your_client_id".to_string(),
//!         client_secret: Some("your_client_secret".to_string()),
//!         auth_url: "https://auth.example.com/authorize".to_string(),
//!         token_url: "https://auth.example.com/token".to_string(),
//!         redirect_url: "http://localhost:8080/callback".to_string(),
//!         resource: "https://mcp.example.com".to_string(),
//!         scopes: vec!["read".to_string(), "write".to_string()],
//!         // From the validated authorization server metadata.
//!         issuer: Some("https://auth.example.com".to_string()),
//!         iss_parameter_supported: true,
//!     };
//!
//!     // Create OAuth client and start the callback server
//!     let oauth_client = OAuth2Client::new(config)?;
//!     let callback_server = OAuth2CallbackServer::new(8080).await?;
//!
//!     // Begin the authorization flow
//!     let flow = oauth_client.begin_authorization();
//!     println!("Open this URL in your browser: {}", flow.auth_url());
//!
//!     let callback = callback_server.wait_for_callback().await?;
//!
//!     // Check the state and issuer of the callback, and exchange its code
//!     let token = oauth_client.exchange_code(flow, callback).await?;
//!     println!("Access token obtained!");
//!
//!     Ok(())
//! }
//! ```
//!
//! ### Protecting an MCP HTTP Server
//! ```no_run
//! use std::{collections::HashMap, sync::Arc};
//!
//! use async_trait::async_trait;
//! use tmcp::{
//!     Result, Server, ServerCtx, ServerHandler,
//!     auth::{
//!         ProtectedResourceMetadata,
//!         server::{AuthConfig, JwtValidator},
//!     },
//!     schema::{ClientCapabilities, Cursor, Implementation, InitializeResult, ListToolsResult, ServerCapabilities},
//! };
//!
//! #[tokio::main]
//! async fn main() -> Result<()> {
//! struct MyServer;
//!
//! #[async_trait]
//! impl ServerHandler for MyServer {
//!     async fn initialize(
//!         &self,
//!         _ctx: &ServerCtx,
//!         _protocol_version: schema::ProtocolVersion,
//!         _capabilities: ClientCapabilities,
//!         _client_info: Implementation,
//!     ) -> Result<InitializeResult> {
//!         Ok(InitializeResult::new("protected-server")
//!             .with_version("1.0.0")
//!             .with_capabilities(ServerCapabilities::default().with_tools(None)))
//!     }
//!
//!     async fn list_tools(&self, _ctx: &ServerCtx, _cursor: Option<Cursor>) -> Result<ListToolsResult> {
//!         Ok(ListToolsResult::default())
//!     }
//! }
//!
//! let validator = Arc::new(JwtValidator::new(
//!     "https://issuer.example.com",
//!     ["tmcp"],
//!     "https://issuer.example.com/.well-known/jwks.json",
//! )?);
//!
//! let auth = AuthConfig::new("https://example.com", validator)
//!     .with_endpoint_path("/mcp");
//! Server::new(|| MyServer)
//!     .http("127.0.0.1:8080")
//!     .with_auth(&auth)
//!     .serve()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! ### Dynamic Client Registration
//! ```no_run
//! use tmcp::auth::{
//!     ClientMetadata, DynamicRegistrationClient, DynamicRegistrationConfig, OAuth2Client,
//! };
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Option 1: Automatic registration with discovery
//!     let oauth_client = OAuth2Client::register_dynamic(DynamicRegistrationConfig {
//!         auth_url: "https://auth.example.com/authorize".to_string(),
//!         token_url: "https://auth.example.com/token".to_string(),
//!         resource: "https://mcp.example.com".to_string(),
//!         registration_endpoint: None, // Will discover registration endpoint
//!         metadata: ClientMetadata::new("My MCP Client", "http://localhost:8080/callback")
//!             .with_scopes(&["read".to_string()]),
//!         issuer: Some("https://auth.example.com".to_string()),
//!         iss_parameter_supported: true,
//!     })
//!     .await?;
//!
//!     // Option 2: Manual registration with custom metadata
//!     let registration_client = DynamicRegistrationClient::default();
//!     let metadata = ClientMetadata::new("My Client", "http://localhost:8080/callback")
//!         .with_resource("https://mcp.example.com")
//!         .with_scopes(&["read".to_string()])
//!         .with_contacts(vec!["admin@example.com".to_string()]);
//!
//!     let response = registration_client
//!         .register("https://auth.example.com/register", metadata, None)
//!         .await?;
//!
//!     println!("Client ID: {}", response.client_id);
//!     Ok(())
//! }
//! ```
//!
//! ## Integration with MCP Client
//!
//! The OAuth module integrates seamlessly with the MCP client:
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use tmcp::{
//!     Client,
//!     auth::{OAuth2Client, OAuth2Config},
//! };
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let config = OAuth2Config {
//!         client_id: "your_client_id".to_string(),
//!         client_secret: Some("your_client_secret".to_string()),
//!         auth_url: "https://auth.example.com/authorize".to_string(),
//!         token_url: "https://auth.example.com/token".to_string(),
//!         redirect_url: "http://localhost:8080/callback".to_string(),
//!         resource: "https://mcp.example.com".to_string(),
//!         scopes: vec!["read".to_string()],
//!     };
//!     let oauth_client = Arc::new(OAuth2Client::new(config)?);
//!
//!     let mut mcp_client = Client::new("my-app", "1.0.0");
//!     let init_result = mcp_client
//!         .connect_http_with_oauth("https://mcp.example.com", oauth_client)
//!         .await?;
//!
//!     Ok(())
//! }
//! ```
//!
//! ## Security Considerations
//!
//! - Always use HTTPS for production OAuth endpoints
//! - Store client secrets securely (environment variables, secure vaults)
//! - Implement proper CSRF token validation
//! - Use PKCE for all authorization code flows
//! - Validate SSL certificates in production
//!
//! ## Standards Compliance
//!
//! This implementation follows:
//! - OAuth 2.0 (RFC 6749)
//! - OAuth 2.0 PKCE (RFC 7636)
//! - OAuth 2.0 Dynamic Client Registration (RFC 7591)
//! - OAuth 2.0 Authorization Server Metadata (RFC 8414)
//! - OAuth 2.0 Protected Resource Metadata (RFC 9728)
//! - OpenID Connect Discovery
//! - Model Context Protocol Authorization Specification

/// The Bearer challenge of a refused request.
pub(crate) mod challenge;
/// OAuth 2.0 discovery helpers.
mod discovery;
/// OAuth 2.0 Dynamic Client Registration support.
mod dynamic_registration;
/// OAuth 2.0 client implementation and callback server.
mod oauth_client;
/// OAuth 2.1 resource-server support for tmcp servers.
pub mod server;
/// Shared URL and header helpers for OAuth components.
pub(crate) mod util;

pub use discovery::{
    AuthorizationDiscoveryClient, AuthorizationServerDiscovery, AuthorizationServerMetadata,
    ClientIdMetadataDocument, ProtectedResourceDiscovery, ProtectedResourceMetadata,
};
pub use dynamic_registration::{
    ClientMetadata, ClientRegistrationResponse, DynamicRegistrationClient, RegistrationError,
};
pub use oauth_client::{
    AuthorizationFlow, DynamicRegistrationConfig, OAuth2CallbackServer, OAuth2Client, OAuth2Config,
    OAuth2Token, TokenStore, TokenStoreGuard,
};
