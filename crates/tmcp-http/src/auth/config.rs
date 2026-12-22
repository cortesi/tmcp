//! The configuration of an OAuth client at one authorization server.

use std::fmt;

use tmcp::Error;
use url::Url;

use super::{discovery::AuthorizationServerMetadata, registration::ClientMetadata};

/// Token endpoint authentication without a secret.
pub(super) const AUTH_NONE: &str = "none";
/// Token endpoint authentication with the secret in an HTTP header.
pub(super) const AUTH_BASIC: &str = "client_secret_basic";
/// Token endpoint authentication with the secret in the request body.
pub(super) const AUTH_POST: &str = "client_secret_post";

/// OAuth2 client configuration values.
///
/// [`Self::new`] and [`Self::register`] fill it from the metadata of the
/// authorization server, and check what MCP requires of the server. Write the
/// fields yourself only for a server that publishes no metadata.
///
/// An application that keeps a sign-in for later must store every field,
/// beside the token. A refresh in a new process fails without the client ID,
/// the secret, its place ([`Self::client_secret_in_body`]), the token URL, the
/// resource, and the issuer, which each stored token must name too. The other
/// fields serve the next authorization flow.
#[derive(Clone, Default)]
pub struct OAuth2Config {
    /// OAuth client identifier.
    pub client_id: String,
    /// OAuth client secret, if applicable.
    pub client_secret: Option<String>,
    /// Whether the secret goes in the body of a token request
    /// (`client_secret_post`) and not in its header (`client_secret_basic`).
    pub client_secret_in_body: bool,
    /// Authorization endpoint URL.
    pub auth_url: String,
    /// Token endpoint URL.
    pub token_url: String,
    /// Redirect/callback URL.
    pub redirect_url: String,
    /// Resource audience for MCP. An empty one is not sent.
    pub resource: String,
    /// Requested OAuth scopes.
    pub scopes: Vec<String>,
    /// The issuer identifier of the authorization server, from its validated
    /// metadata.
    ///
    /// Each authorization flow records it, and checks the `iss` of the
    /// authorization response against it (RFC 9207). The client's tokens
    /// are bound to it: a token of another issuer, or of none, is refused.
    /// Credentials belong to one authorization server, so a store keys them
    /// by issuer.
    pub issuer: Option<String>,
    /// Whether the metadata of the authorization server sets
    /// `authorization_response_iss_parameter_supported`. An authorization
    /// response without `iss` then fails.
    pub iss_parameter_supported: bool,
}

impl fmt::Debug for OAuth2Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2Config")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("client_secret_in_body", &self.client_secret_in_body)
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("redirect_url", &self.redirect_url)
            .field("resource", &self.resource)
            .field("scopes", &self.scopes)
            .field("issuer", &self.issuer)
            .field("iss_parameter_supported", &self.iss_parameter_supported)
            .finish()
    }
}

impl OAuth2Config {
    /// Create the configuration of a client that `server` knows as
    /// `client_id`: a pre-registered client, or one from an earlier
    /// registration.
    ///
    /// `resource` is the `resource` of the protected resource metadata.
    ///
    /// # Errors
    ///
    /// Fails when the server does not advertise PKCE with `S256`, which MCP
    /// requires.
    pub fn new(
        server: &AuthorizationServerMetadata,
        client_id: impl Into<String>,
        redirect_url: impl Into<String>,
        resource: impl Into<String>,
    ) -> Result<Self, Error> {
        require_s256(server)?;
        Ok(Self {
            client_id: client_id.into(),
            client_secret: None,
            client_secret_in_body: secret_method(server) == AUTH_POST,
            auth_url: server.authorization_endpoint.clone(),
            token_url: server.token_endpoint.clone(),
            redirect_url: redirect_url.into(),
            resource: resource.into(),
            scopes: Vec::new(),
            issuer: Some(server.issuer.clone()),
            iss_parameter_supported: server.authorization_response_iss_parameter_supported
                == Some(true),
        })
    }

    /// Identify `client` to `server`, and create its configuration, with the
    /// first redirect URI and the scopes of `client`.
    ///
    /// A client with a client ID metadata document uses the URL of the
    /// document as its ID where the server supports it. Any other client uses
    /// dynamic client registration, which the MCP specification deprecates.
    /// Keep the result to use the registration again: each call registers a
    /// new client.
    ///
    /// # Errors
    ///
    /// Fails when the server does not advertise PKCE with `S256`, when the URL
    /// of the document is not an HTTPS URL with a path, and when the server
    /// supports neither way to identify the client. The client then needs a
    /// pre-registered ID: see [`Self::new`].
    pub async fn register(
        server: &AuthorizationServerMetadata,
        client: &ClientMetadata,
        resource: impl Into<String>,
    ) -> Result<Self, Error> {
        require_s256(server)?;
        let redirect_url = client
            .redirect_uris
            .as_ref()
            .and_then(|uris| uris.first())
            .ok_or_else(|| {
                Error::InvalidConfiguration("the client metadata has no redirect URI".to_owned())
            })?;
        let scopes = client.scope.as_deref().unwrap_or_default();
        let scopes = scopes.split_whitespace().map(str::to_owned);
        if let Some(client_id) = &client.client_id
            && server.client_id_metadata_document_supported == Some(true)
        {
            require_document_url(client_id)?;
            return Ok(Self::new(server, client_id, redirect_url, resource)?.with_scopes(scopes));
        }
        let Some(endpoint) = &server.registration_endpoint else {
            return Err(Error::InvalidConfiguration(format!(
                "the authorization server `{}` registers no clients: it needs a pre-registered \
                 client ID",
                server.issuer
            )));
        };

        let mut request = client.clone();
        // The server can require a secret of every client.
        if request.token_endpoint_auth_method.as_deref() == Some(AUTH_NONE)
            && let Some(methods) = &server.token_endpoint_auth_methods_supported
            && !methods.iter().any(|method| method == AUTH_NONE)
        {
            request.token_endpoint_auth_method = Some(secret_method(server).to_owned());
        }
        let registered = request.register(endpoint).await?;
        if let Some(uris) = &registered.redirect_uris
            && !uris.contains(redirect_url)
        {
            return Err(Error::authorization_failed(format!(
                "the authorization server registered the redirect URIs {uris:?}, without \
                 `{redirect_url}`"
            )));
        }
        // A secret without a stated method is one that the server expects.
        let method = match (
            &registered.token_endpoint_auth_method,
            &registered.client_secret,
        ) {
            (Some(method), _) => method,
            (None, Some(_)) => secret_method(server),
            (None, None) => AUTH_NONE,
        };
        let allowed: Option<Vec<_>> = registered
            .scope
            .as_ref()
            .map(|scope| scope.split_whitespace().collect());
        let scopes = scopes.filter(|scope| {
            allowed
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&scope.as_str()))
        });
        let mut config =
            Self::new(server, registered.client_id, redirect_url, resource)?.with_scopes(scopes);
        config.client_secret_in_body = method == AUTH_POST;
        config.client_secret = registered.client_secret.filter(|_| method != AUTH_NONE);
        Ok(config)
    }

    /// Set the secret of a confidential client.
    pub fn with_client_secret(mut self, secret: impl Into<String>) -> Self {
        self.client_secret = Some(secret.into());
        self
    }

    /// Set the scopes to request.
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }
}

/// Refuse a server that does not advertise PKCE with `S256`.
fn require_s256(server: &AuthorizationServerMetadata) -> Result<(), Error> {
    let methods = server.code_challenge_methods_supported.as_deref();
    if methods.is_some_and(|methods| methods.iter().any(|method| method == "S256")) {
        Ok(())
    } else {
        Err(Error::authorization_failed(format!(
            "the authorization server `{}` does not advertise PKCE with S256",
            server.issuer
        )))
    }
}

/// Refuse a client ID that cannot be the URL of a metadata document: it needs
/// HTTPS and a path.
fn require_document_url(client_id: &str) -> Result<(), Error> {
    if Url::parse(client_id).is_ok_and(|url| url.scheme() == "https" && url.path() != "/") {
        Ok(())
    } else {
        Err(Error::InvalidConfiguration(format!(
            "the client ID `{client_id}` is not an HTTPS URL with a path, as a client ID metadata \
             document needs"
        )))
    }
}

/// Return how `server` takes the secret of a client: in the header, which is
/// the default, or in the body when it lists only that.
fn secret_method(server: &AuthorizationServerMetadata) -> &'static str {
    let lists = |method: &str| {
        let methods = server.token_endpoint_auth_methods_supported.as_deref();
        methods.is_some_and(|methods| methods.iter().any(|listed| listed == method))
    };
    if lists(AUTH_POST) && !lists(AUTH_BASIC) {
        AUTH_POST
    } else {
        AUTH_BASIC
    }
}
