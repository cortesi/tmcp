use std::collections::HashMap;

use reqwest::header::AUTHORIZATION;
use serde::{Deserialize, Serialize};
use tmcp::Error;

use super::{discovery::AuthorizationDiscoveryClient, util::bearer_header};
use crate::http::is_loopback_http_url;

/// Client metadata for dynamic registration as per RFC7591
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientMetadata {
    /// Array of redirection URIs for use in redirect-based flows
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_uris: Option<Vec<String>>,

    /// Human-readable name of the client
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,

    /// URL of the home page of the client
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_uri: Option<String>,

    /// URL that references a logo for the client
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_uri: Option<String>,

    /// OAuth 2.0 scope values that the client can use
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,

    /// OAuth 2.0 grant types the client can use
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_types: Option<Vec<String>>,

    /// OAuth 2.0 response types the client can use
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_types: Option<Vec<String>>,

    /// Authentication method for the token endpoint
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<String>,

    /// Contacts for the client (usually email addresses)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contacts: Option<Vec<String>>,

    /// Software ID (UUID) for the client software
    #[serde(skip_serializing_if = "Option::is_none")]
    pub software_id: Option<String>,

    /// Version of the client software
    #[serde(skip_serializing_if = "Option::is_none")]
    pub software_version: Option<String>,

    /// URL for the client's terms of service
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tos_uri: Option<String>,

    /// URL for the client's privacy policy
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_uri: Option<String>,

    /// MCP-specific: resource parameter for audience binding
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,

    /// The kind of client for OpenID Connect registration: `native` or
    /// `web`. Registration fills it in from the redirect URIs when it is
    /// `None`: `native` when every one is loopback, and else `web`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application_type: Option<String>,

    /// The client ID of a client ID metadata document, which must equal the
    /// URL of the document. Registration requests leave it out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,

    /// Additional metadata fields
    #[serde(flatten)]
    pub additional: HashMap<String, serde_json::Value>,
}

impl ClientMetadata {
    /// Create a new ClientMetadata with minimal required fields for MCP
    pub fn new(client_name: impl Into<String>, redirect_uri: impl Into<String>) -> Self {
        Self {
            redirect_uris: Some(vec![redirect_uri.into()]),
            client_name: Some(client_name.into()),
            client_uri: None,
            logo_uri: None,
            scope: None,
            grant_types: Some(vec!["authorization_code".to_string()]),
            response_types: Some(vec!["code".to_string()]),
            token_endpoint_auth_method: Some("client_secret_basic".to_string()),
            contacts: None,
            software_id: None,
            software_version: None,
            tos_uri: None,
            policy_uri: None,
            resource: None,
            application_type: None,
            client_id: None,
            additional: HashMap::new(),
        }
    }

    /// Return the application type that the redirect URIs imply: `native`
    /// when every one is a loopback URL, and else `web`.
    pub fn implied_application_type(&self) -> &'static str {
        let uris = self.redirect_uris.as_deref().unwrap_or_default();
        if !uris.is_empty() && uris.iter().all(|uri| is_loopback_http_url(uri)) {
            "native"
        } else {
            "web"
        }
    }

    /// Set the resource parameter for MCP
    pub fn with_resource(mut self, resource: impl Into<String>) -> Self {
        self.resource = Some(resource.into());
        self
    }

    /// Set the scopes
    pub fn with_scopes(mut self, scopes: &[String]) -> Self {
        self.scope = Some(scopes.join(" "));
        self
    }

    /// Set the client URI
    pub fn with_client_uri(mut self, uri: impl Into<String>) -> Self {
        self.client_uri = Some(uri.into());
        self
    }

    /// Set the contacts
    pub fn with_contacts(mut self, contacts: Vec<String>) -> Self {
        self.contacts = Some(contacts);
        self
    }

    /// Set the software information
    pub fn with_software_info(
        mut self,
        software_id: impl Into<String>,
        software_version: impl Into<String>,
    ) -> Self {
        self.software_id = Some(software_id.into());
        self.software_version = Some(software_version.into());
        self
    }

    /// Set the token endpoint auth method
    pub fn with_token_endpoint_auth_method(mut self, method: impl Into<String>) -> Self {
        self.token_endpoint_auth_method = Some(method.into());
        self
    }
}

/// Response from dynamic client registration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientRegistrationResponse {
    /// The client identifier
    pub client_id: String,

    /// The client secret (if issued)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,

    /// Time at which the client identifier was issued (seconds since epoch)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id_issued_at: Option<u64>,

    /// Time at which the client secret will expire (0 = no expiration)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret_expires_at: Option<u64>,

    /// All registered metadata about the client
    #[serde(flatten)]
    pub metadata: ClientMetadata,
}

/// Error response from registration endpoint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrationError {
    /// Error code
    pub error: String,

    /// Human-readable error description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_description: Option<String>,
}

/// Dynamic client registration client
pub struct DynamicRegistrationClient {
    /// HTTP client used for registration requests.
    http_client: reqwest::Client,
}

impl Default for DynamicRegistrationClient {
    fn default() -> Self {
        Self {
            http_client: reqwest::Client::new(),
        }
    }
}

impl DynamicRegistrationClient {
    /// Create a registration client for one endpoint.
    pub fn for_endpoint(endpoint: &str) -> Result<Self, Error> {
        let mut builder = reqwest::Client::builder();
        if is_loopback_http_url(endpoint) {
            builder = builder.no_proxy();
        }
        let http_client = builder.build().map_err(|error| {
            Error::Transport(format!("Failed to build registration HTTP client: {error}"))
        })?;
        Ok(Self { http_client })
    }

    /// Register a client with the authorization server
    pub async fn register(
        &self,
        registration_endpoint: &str,
        metadata: ClientMetadata,
        access_token: Option<&str>,
    ) -> Result<ClientRegistrationResponse, Error> {
        let mut metadata = metadata;
        if metadata.application_type.is_none() {
            metadata.application_type = Some(metadata.implied_application_type().to_owned());
        }
        let mut request = self
            .http_client
            .post(registration_endpoint)
            .json(&metadata)
            .header("Content-Type", "application/json");

        // Add authorization header if provided (for protected registration
        // endpoints)
        if let Some(token) = access_token {
            request = request.header(AUTHORIZATION, bearer_header(token)?);
        }

        let response = request
            .send()
            .await
            .map_err(|e| Error::Transport(format!("Failed to send registration request: {e}")))?;

        let status = response.status();

        if status.is_success() {
            let registration_response = response
                .json::<ClientRegistrationResponse>()
                .await
                .map_err(|e| {
                    Error::InvalidConfiguration(format!(
                        "Failed to parse registration response: {e}"
                    ))
                })?;

            Ok(registration_response)
        } else {
            // Try to parse error response
            match response.json::<RegistrationError>().await {
                // An OpenID Connect server checks the redirect URIs against
                // the application type.
                Ok(error) if error.error == "invalid_redirect_uri" => {
                    Err(Error::authorization_failed(format!(
                        "Registration refused the redirect URIs {:?} for application_type \
                         `{}`: {}",
                        metadata.redirect_uris.unwrap_or_default(),
                        metadata.application_type.unwrap_or_default(),
                        error.error_description.unwrap_or_default()
                    )))
                }
                Ok(error) => Err(Error::authorization_failed(format!(
                    "Registration failed: {} - {}",
                    error.error,
                    error.error_description.unwrap_or_default()
                ))),
                Err(_) => Err(Error::authorization_failed(format!(
                    "Registration failed with status: {status}"
                ))),
            }
        }
    }

    /// Discover the registration endpoint from OAuth metadata
    pub async fn discover_registration_endpoint(
        &self,
        issuer_url: &str,
    ) -> Result<Option<String>, Error> {
        let discovery_client = AuthorizationDiscoveryClient::new();
        let metadata = discovery_client
            .discover_authorization_server_metadata(issuer_url)
            .await?;
        Ok(metadata.registration_endpoint)
    }
}

use super::oauth_client::OAuth2Config;

impl OAuth2Config {
    /// Create an `OAuth2Config` from a dynamic registration response.
    ///
    /// Fails when the identity provider's response does not include any
    /// registered `redirect_uris`, since silently substituting a redirect
    /// URL would misroute the authorization flow.
    pub fn from_registration(
        registration: ClientRegistrationResponse,
        auth_url: String,
        token_url: String,
        resource: String,
    ) -> Result<Self, Error> {
        let redirect_url = registration
            .metadata
            .redirect_uris
            .and_then(|uris| uris.first().cloned())
            .ok_or_else(|| {
                Error::InvalidConfiguration(
                    "Registration response missing redirect_uris".to_string(),
                )
            })?;

        Ok(Self {
            client_id: registration.client_id,
            client_secret: registration.client_secret,
            auth_url,
            token_url,
            redirect_url,
            resource,
            scopes: registration
                .metadata
                .scope
                .map(|s| s.split_whitespace().map(String::from).collect())
                .unwrap_or_default(),
            issuer: None,
            iss_parameter_supported: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_type_follows_the_redirect_uris() {
        let native = ClientMetadata::new("Client", "http://127.0.0.1:8080/callback");
        assert_eq!(native.implied_application_type(), "native");
        let web = ClientMetadata::new("Client", "https://client.example.com/callback");
        assert_eq!(web.implied_application_type(), "web");
        let mut mixed = native;
        mixed
            .redirect_uris
            .get_or_insert_with(Vec::new)
            .push("https://client.example.com/callback".to_owned());
        assert_eq!(mixed.implied_application_type(), "web");
    }

    #[test]
    fn test_client_metadata_creation() {
        let metadata = ClientMetadata::new("Test Client", "http://localhost:8080/callback")
            .with_resource("https://example.com/api")
            .with_scopes(&["read".to_string(), "write".to_string()])
            .with_contacts(vec!["admin@example.com".to_string()]);

        assert_eq!(metadata.client_name, Some("Test Client".to_string()));
        assert_eq!(
            metadata.redirect_uris,
            Some(vec!["http://localhost:8080/callback".to_string()])
        );
        assert_eq!(
            metadata.resource,
            Some("https://example.com/api".to_string())
        );
        assert_eq!(metadata.scope, Some("read write".to_string()));
        assert_eq!(
            metadata.grant_types,
            Some(vec!["authorization_code".to_string()])
        );
    }

    #[test]
    fn registration_client_accepts_loopback_and_remote_http_endpoints() {
        for endpoint in [
            "http://localhost",
            "https://LOCALHOST/register",
            "http://127.20.30.40:8080/register",
            "https://[::1]/register",
            "https://example.com/register",
        ] {
            DynamicRegistrationClient::for_endpoint(endpoint).expect(endpoint);
        }
    }

    #[test]
    fn test_client_metadata_serialization() {
        let metadata = ClientMetadata::new("Test Client", "http://localhost:8080/callback");

        let json = serde_json::to_string(&metadata).unwrap();
        assert!(json.contains("\"client_name\":\"Test Client\""));
        assert!(json.contains("\"redirect_uris\":[\"http://localhost:8080/callback\"]"));
        assert!(json.contains("\"grant_types\":[\"authorization_code\"]"));
    }

    #[test]
    fn from_registration_requires_redirect_uris() {
        let mut metadata = ClientMetadata::new("Test", "http://localhost:8080/callback");
        metadata.redirect_uris = None;
        let registration = ClientRegistrationResponse {
            client_id: "client".to_string(),
            client_secret: None,
            client_id_issued_at: None,
            client_secret_expires_at: None,
            metadata,
        };

        let err = OAuth2Config::from_registration(
            registration,
            "https://auth.example.com".to_string(),
            "https://auth.example.com/token".to_string(),
            "https://mcp.example.com".to_string(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("redirect_uris"));
    }
}
