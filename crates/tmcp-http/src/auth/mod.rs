//! OAuth 2.1 authorization for MCP over HTTP.
//!
//! # Clients
//!
//! A request that needs authorization fails with
//! [`tmcp::Error::AuthorizationFailed`], which carries the challenge of the
//! server. From there, one path leads to a connection:
//!
//! 1. [`ProtectedResource::discover`] finds the metadata of the server, and
//!    [`ProtectedResource::authorization_server`] that of its authorization
//!    server.
//! 2. The client identifies itself. [`OAuth2Config::new`] takes a
//!    pre-registered client ID. [`OAuth2Config::register`] uses a client ID
//!    metadata document where the server supports it, or else dynamic client
//!    registration.
//! 3. [`OAuth2Client::begin_authorization`] starts a flow. The user visits its
//!    URL, and [`OAuth2CallbackServer`] or the application's own redirect
//!    handler receives the [`AuthorizationCallback`].
//! 4. [`OAuth2Client::exchange_code`] checks the callback and gets the token.
//! 5. [`ClientHttpExt::connect_http_with_oauth`] connects. The connection
//!    refreshes the token as needed.
//!
//! A later request can need more scopes. Its error names them, and
//! [`OAuth2Client::begin_step_up`] starts a flow for them on the same client,
//! so the connection stays open. Limit the attempts: a server can refuse a
//! token however often it is replaced.
//!
//! The `dynamic_registration` example shows the whole path. The `oauth_client`
//! example has a pre-registered client ID.
//!
//! # Servers
//!
//! [`server`] validates bearer tokens and publishes the protected resource
//! metadata. The `oauth_server` example shows it.
//!
//! [`ClientHttpExt::connect_http_with_oauth`]: crate::ClientHttpExt::connect_http_with_oauth

/// Authorization flows and the callback server.
mod callback;
/// The Bearer challenge of a refused request.
pub(crate) mod challenge;
/// The configuration of an OAuth client.
mod config;
/// Discovery of resource and authorization server metadata.
mod discovery;
/// The OAuth client and its token.
mod oauth_client;
/// Client metadata and dynamic registration.
mod registration;
/// OAuth 2.1 resource-server support for tmcp servers.
pub mod server;
/// Shared URL, header, and HTTP helpers for OAuth components.
pub(crate) mod util;

pub use callback::{AuthorizationCallback, AuthorizationFlow, OAuth2CallbackServer};
pub use config::OAuth2Config;
pub use discovery::{AuthorizationServerMetadata, ProtectedResource, ProtectedResourceMetadata};
pub use oauth_client::{OAuth2Client, OAuth2Token, TokenStore, TokenStoreGuard};
pub use registration::ClientMetadata;
