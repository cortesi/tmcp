//! Discovery of the authorization that a server needs: its protected resource
//! metadata (RFC 9728), and the metadata of its authorization servers
//! (RFC 8414 and OpenID Connect Discovery).

use std::{collections::HashMap, time::Duration};

use http::{HeaderMap, header::CONTENT_TYPE};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tmcp::{AuthChallenge, Error};
use url::Url;

use super::util::{http_client_builder, require_https_or_loopback};

/// Well-known path segment for protected resource metadata discovery.
const WELL_KNOWN_PROTECTED_RESOURCE: &str = "oauth-protected-resource";
/// Well-known path segment for OAuth authorization server metadata discovery.
const WELL_KNOWN_AUTHORIZATION_SERVER: &str = "oauth-authorization-server";
/// Well-known path segment for OpenID Connect discovery metadata.
const WELL_KNOWN_OPENID_CONFIGURATION: &str = "openid-configuration";
/// Timeout of one metadata request.
const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum metadata document size accepted from discovery endpoints.
const MAX_METADATA_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Protected resource metadata as defined by RFC 9728.
pub struct ProtectedResourceMetadata {
    /// Resource identifier for the protected resource.
    pub resource: String,
    /// Authorization server issuer URLs that can issue tokens for this
    /// resource.
    pub authorization_servers: Vec<String>,
    /// Optional list of supported scopes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes_supported: Option<Vec<String>>,
    /// Optional list of supported bearer token methods.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_methods_supported: Option<Vec<String>>,
    /// Optional URL to resource documentation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_documentation: Option<String>,
    /// Additional metadata fields.
    #[serde(flatten)]
    pub additional: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Authorization server metadata from RFC 8414 or OpenID Connect discovery.
pub struct AuthorizationServerMetadata {
    /// Issuer identifier for the authorization server.
    pub issuer: String,
    /// Authorization endpoint URL.
    pub authorization_endpoint: String,
    /// Token endpoint URL.
    pub token_endpoint: String,
    /// Revocation endpoint URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    /// Dynamic client registration endpoint URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registration_endpoint: Option<String>,
    /// Supported scopes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes_supported: Option<Vec<String>>,
    /// Supported response types.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_types_supported: Option<Vec<String>>,
    /// Supported grant types.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_types_supported: Option<Vec<String>>,
    /// Supported token endpoint authentication methods.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
    /// Supported PKCE challenge methods. MCP needs a server that lists
    /// `S256`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_challenge_methods_supported: Option<Vec<String>>,
    /// Whether Client ID metadata documents are supported. A client that
    /// can publish one prefers it to dynamic registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id_metadata_document_supported: Option<bool>,
    /// Whether the server puts `iss` in its authorization responses
    /// (RFC 9207). See [`crate::auth::OAuth2Config::iss_parameter_supported`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_response_iss_parameter_supported: Option<bool>,
    /// Additional metadata fields.
    #[serde(flatten)]
    pub additional: HashMap<String, Value>,
}

impl AuthorizationServerMetadata {
    /// Discover the metadata of the authorization server `issuer`.
    ///
    /// # Errors
    ///
    /// Fails for a remote issuer without HTTPS, and when no document names
    /// exactly this issuer.
    pub async fn discover(issuer: &str) -> Result<Self, Error> {
        require_https_or_loopback(issuer, "authorization server issuer")?;
        let mut errors = Vec::new();
        for url in authorization_server_metadata_urls(&parse_url(issuer)?) {
            match fetch_json::<Self>(&url).await {
                Ok(metadata) if metadata.issuer == issuer => return Ok(metadata),
                Ok(metadata) => errors.push(Error::authorization_failed(format!(
                    "{url} names the issuer `{}`, not `{issuer}`",
                    metadata.issuer
                ))),
                Err(error) => errors.push(error),
            }
        }
        Err(discovery_failed("Authorization server", &errors))
    }
}

/// An MCP server as a protected resource: what it says about the
/// authorization that it needs.
#[derive(Debug, Clone)]
pub struct ProtectedResource {
    /// The protected resource metadata document.
    pub metadata: ProtectedResourceMetadata,
    /// The URL of the metadata document.
    pub metadata_url: Url,
    /// The scopes that the challenge of the server named.
    pub challenge_scopes: Vec<String>,
}

impl ProtectedResource {
    /// Discover the protected resource metadata of the MCP server at
    /// `endpoint`.
    ///
    /// `challenge` is the one that the server sent, from
    /// [`Error::AuthorizationFailed`]. Its metadata URL comes first, and then
    /// the well-known URLs of the endpoint and of its origin.
    pub async fn discover(
        endpoint: &str,
        challenge: Option<&AuthChallenge>,
    ) -> Result<Self, Error> {
        let endpoint = parse_url(endpoint)?;
        let mut errors = Vec::new();
        let mut candidates = Vec::new();
        if let Some(url) = challenge.and_then(|challenge| challenge.resource_metadata.as_deref()) {
            match challenge_url(&endpoint, url) {
                Ok(url) => candidates.push(url),
                Err(error) => errors.push(error),
            }
        }
        candidates.extend(protected_resource_metadata_urls(&endpoint));
        for metadata_url in candidates {
            match fetch_resource_metadata(&metadata_url, &endpoint).await {
                Ok(metadata) => {
                    return Ok(Self {
                        metadata,
                        metadata_url,
                        challenge_scopes: challenge
                            .map(|challenge| challenge.scopes.clone())
                            .unwrap_or_default(),
                    });
                }
                Err(error) => errors.push(error),
            }
        }
        Err(discovery_failed("Protected resource", &errors))
    }

    /// Return the scopes to request first: those of the challenge, or else
    /// every scope of the metadata. The request omits an empty set.
    pub fn scopes(&self) -> Vec<String> {
        if self.challenge_scopes.is_empty() {
            self.metadata.scopes_supported.clone().unwrap_or_default()
        } else {
            self.challenge_scopes.clone()
        }
    }

    /// Discover the metadata of the authorization server `issuer`, which the
    /// resource must advertise, or of the first one that it advertises.
    pub async fn authorization_server(
        &self,
        issuer: Option<&str>,
    ) -> Result<AuthorizationServerMetadata, Error> {
        let mut advertised = self.metadata.authorization_servers.iter();
        let server = match issuer {
            Some(issuer) => advertised.find(|server| *server == issuer),
            None => advertised.next(),
        };
        let server = server.ok_or_else(|| {
            Error::authorization_failed(match issuer {
                Some(issuer) => format!("the resource does not advertise the issuer `{issuer}`"),
                None => "the resource advertises no authorization server".to_owned(),
            })
        })?;
        AuthorizationServerMetadata::discover(server).await
    }
}

/// Parse a URL that names a server or an endpoint.
fn parse_url(value: &str) -> Result<Url, Error> {
    match Url::parse(value) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(url),
        Ok(_) => Err(Error::InvalidConfiguration(format!(
            "Invalid URL `{value}`: unsupported scheme"
        ))),
        Err(error) => Err(Error::InvalidConfiguration(format!(
            "Invalid URL `{value}`: {error}"
        ))),
    }
}

/// Return the metadata URL of a challenge. Some servers send a path, whose
/// base is the endpoint. Another origin than that of the endpoint needs
/// HTTPS.
fn challenge_url(endpoint: &Url, url: &str) -> Result<Url, Error> {
    let url = endpoint.join(url).map_err(|error| {
        Error::InvalidConfiguration(format!("Invalid resource metadata URL `{url}`: {error}"))
    })?;
    if url.origin() != endpoint.origin() {
        require_https_or_loopback(url.as_str(), "resource metadata URL")?;
    }
    Ok(url)
}

/// Fetch the metadata of the resource at `endpoint` from one candidate URL.
///
/// The `resource` of the document must be the endpoint. A document at the
/// well-known URL of the origin can also name the origin, from which its URL
/// derives.
async fn fetch_resource_metadata(
    metadata_url: &Url,
    endpoint: &Url,
) -> Result<ProtectedResourceMetadata, Error> {
    let metadata = fetch_json::<ProtectedResourceMetadata>(metadata_url).await?;
    let resource = parse_url(&metadata.resource)?;
    let origin = origin_url(endpoint);
    let is_root = *metadata_url == well_known_insert_url(&origin, WELL_KNOWN_PROTECTED_RESOURCE);
    if urls_match(&resource, endpoint) || (is_root && urls_match(&resource, &origin)) {
        Ok(metadata)
    } else {
        Err(Error::authorization_failed(format!(
            "{metadata_url} describes the resource `{}`, not `{endpoint}`",
            metadata.resource
        )))
    }
}

/// Return the root URL of the origin of `url`.
fn origin_url(url: &Url) -> Url {
    let mut origin = url.clone();
    origin.set_path("/");
    origin.set_query(None);
    origin.set_fragment(None);
    origin
}

/// Compare two URLs ignoring trailing slashes.
fn urls_match(left: &Url, right: &Url) -> bool {
    left.as_str().trim_end_matches('/') == right.as_str().trim_end_matches('/')
}

/// Fetch JSON from a URL and deserialize it as the requested type.
///
/// Redirects stay on HTTPS when the URL has it. Response bodies are capped at
/// [`MAX_METADATA_RESPONSE_BYTES`] so a misbehaving endpoint cannot exhaust
/// memory.
async fn fetch_json<T: DeserializeOwned>(url: &Url) -> Result<T, Error> {
    let client = http_client_builder(url.as_str())
        .redirect(Policy::default())
        .https_only(url.scheme() == "https")
        .timeout(METADATA_TIMEOUT)
        .build()
        .map_err(|error| Error::Transport(format!("Failed to create HTTP client: {error}")))?;
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| Error::Transport(format!("Failed to fetch {url}: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Transport(format!("{url} answered with {status}")));
    }
    if !is_json(response.headers()) {
        return Err(Error::Transport(format!("{url} is not application/json")));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::Transport(format!("Failed to read {url}: {error}")))?
    {
        if body.len() + chunk.len() > MAX_METADATA_RESPONSE_BYTES {
            return Err(Error::Transport(format!("{url} is too large")));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|error| Error::InvalidConfiguration(format!("Invalid metadata at {url}: {error}")))
}

/// Return whether a response says that it is JSON.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"))
}

/// Build candidate protected resource metadata URLs from an endpoint: the
/// well-known URL of its path, and that of its origin.
fn protected_resource_metadata_urls(endpoint: &Url) -> Vec<Url> {
    let mut url = well_known_insert_url(endpoint, WELL_KNOWN_PROTECTED_RESOURCE);
    url.set_query(endpoint.query());
    let root = well_known_insert_url(&origin_url(endpoint), WELL_KNOWN_PROTECTED_RESOURCE);
    if url == root {
        vec![root]
    } else {
        vec![url, root]
    }
}

/// Build candidate authorization server metadata URLs from an issuer URL.
fn authorization_server_metadata_urls(issuer: &Url) -> Vec<Url> {
    let mut urls = vec![
        well_known_insert_url(issuer, WELL_KNOWN_AUTHORIZATION_SERVER),
        well_known_insert_url(issuer, WELL_KNOWN_OPENID_CONFIGURATION),
    ];
    let path = issuer.path().trim_end_matches('/');
    if !path.is_empty() {
        let mut appended = origin_url(issuer);
        appended.set_path(&format!(
            "{path}/.well-known/{WELL_KNOWN_OPENID_CONFIGURATION}"
        ));
        urls.push(appended);
    }
    urls
}

/// Insert a well-known segment between the host and the path of a URL.
fn well_known_insert_url(base: &Url, segment: &str) -> Url {
    let mut url = origin_url(base);
    let path = base.path().trim_end_matches('/');
    url.set_path(&format!("/.well-known/{segment}{path}"));
    url
}

/// Return the error of a discovery whose every candidate failed.
fn discovery_failed(subject: &str, errors: &[Error]) -> Error {
    let errors: Vec<_> = errors.iter().map(ToString::to_string).collect();
    Error::authorization_failed(format!(
        "{subject} metadata discovery failed: {}",
        errors.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_names_metadata_at_another_origin_only_with_https() {
        let endpoint = Url::parse("http://mcp.example.com/mcp").unwrap();
        for (url, resolved) in [
            ("/metadata", Some("http://mcp.example.com/metadata")),
            ("http://mcp.example.com/a", Some("http://mcp.example.com/a")),
            (
                "https://other.example.com/a",
                Some("https://other.example.com/a"),
            ),
            ("http://other.example.com/a", None),
        ] {
            let url = challenge_url(&endpoint, url).ok();
            assert_eq!(url.as_ref().map(Url::as_str), resolved);
        }
    }

    #[test]
    fn test_authorization_server_metadata_urls_with_path() {
        let issuer = Url::parse("https://auth.example.com/tenant1").unwrap();
        let urls = authorization_server_metadata_urls(&issuer);

        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec![
                "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example.com/.well-known/openid-configuration/tenant1",
                "https://auth.example.com/tenant1/.well-known/openid-configuration",
            ]
        );
    }

    #[test]
    fn test_protected_resource_metadata_urls_with_path() {
        let resource = Url::parse("https://example.com/public/mcp").unwrap();
        let urls = protected_resource_metadata_urls(&resource);

        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            vec![
                "https://example.com/.well-known/oauth-protected-resource/public/mcp",
                "https://example.com/.well-known/oauth-protected-resource",
            ]
        );
    }
}
