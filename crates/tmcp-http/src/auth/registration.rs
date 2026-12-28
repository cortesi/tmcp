//! The metadata of an OAuth client, and its dynamic registration (RFC 7591).

use std::{collections::HashMap, time::Duration};

use serde::{Deserialize, Serialize};
use tmcp::Error;

use super::{
    config::AUTH_NONE,
    util::{failure, http_client_builder, read_body, require_https_or_loopback},
};
use crate::http::is_loopback_http_url;

/// Timeout of a registration request.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Client metadata as per RFC 7591.
///
/// It is the body of a dynamic registration request, and also the content of
/// a client ID metadata document, which the client publishes at the URL that
/// is its `client_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientMetadata {
    /// Array of redirection URIs for use in redirect-based flows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_uris: Option<Vec<String>>,

    /// Human-readable name of the client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,

    /// URL of the home page of the client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_uri: Option<String>,

    /// URL that references a logo for the client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_uri: Option<String>,

    /// OAuth 2.0 scope values that the client can use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,

    /// OAuth 2.0 grant types the client can use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_types: Option<Vec<String>>,

    /// OAuth 2.0 response types the client can use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_types: Option<Vec<String>>,

    /// Authentication method for the token endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<String>,

    /// Contacts for the client (usually email addresses).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contacts: Option<Vec<String>>,

    /// Software ID (UUID) for the client software.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub software_id: Option<String>,

    /// Version of the client software.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub software_version: Option<String>,

    /// URL for the client's terms of service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tos_uri: Option<String>,

    /// URL for the client's privacy policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_uri: Option<String>,

    /// MCP-specific: resource parameter for audience binding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,

    /// The kind of client for OpenID Connect registration: `native` or
    /// `web`. Registration fills it in from the redirect URIs when it is
    /// `None`: `native` when every one is loopback, and else `web`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application_type: Option<String>,

    /// The client ID of a client ID metadata document, which must equal the
    /// HTTPS URL of the document. Registration requests leave it out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,

    /// Additional metadata fields.
    #[serde(flatten)]
    pub additional: HashMap<String, serde_json::Value>,
}

impl ClientMetadata {
    /// Create the metadata of a public client that uses the authorization
    /// code flow and refreshes its tokens.
    pub fn new(client_name: impl Into<String>, redirect_uri: impl Into<String>) -> Self {
        Self {
            redirect_uris: Some(vec![redirect_uri.into()]),
            client_name: Some(client_name.into()),
            client_uri: None,
            logo_uri: None,
            scope: None,
            grant_types: Some(vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ]),
            response_types: Some(vec!["code".to_string()]),
            token_endpoint_auth_method: Some(AUTH_NONE.to_string()),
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
    fn implied_application_type(&self) -> &'static str {
        let uris = self.redirect_uris.as_deref().unwrap_or_default();
        if !uris.is_empty() && uris.iter().all(|uri| is_loopback_http_url(uri)) {
            "native"
        } else {
            "web"
        }
    }

    /// Set the resource parameter for MCP.
    pub fn with_resource(mut self, resource: impl Into<String>) -> Self {
        self.resource = Some(resource.into());
        self
    }

    /// Set the scopes. An empty set leaves the choice to the server.
    pub fn with_scopes(mut self, scopes: &[String]) -> Self {
        self.scope = (!scopes.is_empty()).then(|| scopes.join(" "));
        self
    }

    /// Set the HTTPS URL of the client ID metadata document, which is the
    /// client ID at a server that supports such documents.
    pub fn with_client_id(mut self, url: impl Into<String>) -> Self {
        self.client_id = Some(url.into());
        self
    }

    /// Set the client URI.
    pub fn with_client_uri(mut self, uri: impl Into<String>) -> Self {
        self.client_uri = Some(uri.into());
        self
    }

    /// Set the contacts.
    pub fn with_contacts(mut self, contacts: Vec<String>) -> Self {
        self.contacts = Some(contacts);
        self
    }

    /// Set the software information.
    pub fn with_software_info(
        mut self,
        software_id: impl Into<String>,
        software_version: impl Into<String>,
    ) -> Self {
        self.software_id = Some(software_id.into());
        self.software_version = Some(software_version.into());
        self
    }

    /// Set the token endpoint auth method.
    pub fn with_token_endpoint_auth_method(mut self, method: impl Into<String>) -> Self {
        self.token_endpoint_auth_method = Some(method.into());
        self
    }

    /// Register the client at a registration endpoint.
    pub(super) async fn register(mut self, endpoint: &str) -> Result<RegisteredClient, Error> {
        require_https_or_loopback(endpoint, "registration endpoint")?;
        self.client_id = None;
        if self.application_type.is_none() {
            self.application_type = Some(self.implied_application_type().to_owned());
        }
        let client = http_client_builder(endpoint)
            .timeout(REGISTRATION_TIMEOUT)
            .build()
            .map_err(|error| Error::Transport(format!("Failed to create HTTP client: {error}")))?;
        let response = client
            .post(endpoint)
            .json(&self)
            .send()
            .await
            .map_err(|error| Error::Transport(format!("Failed to register: {}", failure(error))))?;
        let status = response.status();
        let body = read_body(response, "the registration response").await;
        if status.is_success() {
            // The error of the parser can quote a value of the response, such
            // as the client secret.
            return serde_json::from_slice(&body?).map_err(|error| {
                Error::authorization_failed(format!(
                    "Invalid registration response: line {}, column {}",
                    error.line(),
                    error.column()
                ))
            });
        }
        let refusal = body
            .ok()
            .and_then(|body| serde_json::from_slice::<RegistrationError>(&body).ok());
        Err(Error::authorization_failed(match refusal {
            // An OpenID Connect server checks the redirect URIs against the
            // application type.
            Some(refusal) if refusal.error == "invalid_redirect_uri" => format!(
                "Registration refused the redirect URIs {:?} for application_type `{}`: {}",
                self.redirect_uris.unwrap_or_default(),
                self.application_type.unwrap_or_default(),
                refusal.error_description
            ),
            Some(refusal) => format!(
                "Registration failed: {} - {}",
                refusal.error, refusal.error_description
            ),
            None => format!("Registration failed with status: {status}"),
        }))
    }
}

/// What a client needs of a registration response.
#[derive(Deserialize)]
pub(super) struct RegisteredClient {
    /// The client identifier.
    pub client_id: String,
    /// The client secret, if the server issued one.
    pub client_secret: Option<String>,
    /// The registered authentication method for the token endpoint.
    pub token_endpoint_auth_method: Option<String>,
    /// The registered redirect URIs.
    pub redirect_uris: Option<Vec<String>>,
    /// The scopes that the client can request.
    pub scope: Option<String>,
}

/// The error response of a registration endpoint.
#[derive(Deserialize)]
struct RegistrationError {
    /// Error code.
    error: String,
    /// Human-readable error description.
    #[serde(default)]
    error_description: String,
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
    fn metadata_serializes_only_what_is_set() {
        let metadata = ClientMetadata::new("Test Client", "http://localhost:8080/callback")
            .with_resource("https://example.com/api")
            .with_scopes(&["read".to_string(), "write".to_string()])
            .with_contacts(vec!["admin@example.com".to_string()]);
        assert_eq!(
            serde_json::to_value(&metadata).unwrap(),
            serde_json::json!({
                "client_name": "Test Client",
                "redirect_uris": ["http://localhost:8080/callback"],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "resource": "https://example.com/api",
                "scope": "read write",
                "contacts": ["admin@example.com"],
            })
        );
        assert_eq!(metadata.with_scopes(&[]).scope, None);
    }
}
