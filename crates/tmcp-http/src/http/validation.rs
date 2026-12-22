//! Request validation helpers shared by the HTTP server handlers.

use std::{error::Error as StdError, result::Result as StdResult};

use axum::{
    Json,
    body::{self, Body},
    extract::Request,
    http::{HeaderMap, StatusCode, header, uri::Authority},
    response::{IntoResponse, Response},
};
use tmcp::schema::{
    ErrorObject, INVALID_REQUEST, JSONRPC_VERSION, JSONRPCErrorResponse, JSONRPCMessage,
    JSONRPCResponse,
};
use url::Url;

use super::{CorsPolicy, endpoint::is_loopback_host};

/// Maximum accepted HTTP request body size.
const MAX_HTTP_BODY_SIZE: usize = 2 * 1024 * 1024;

/// Result type used for origin validation checks.
pub(super) type OriginResult = StdResult<(), Box<Response>>;

/// Build a 403 response for an invalid Origin header.
fn forbidden_origin() -> Box<Response> {
    Box::new((StatusCode::FORBIDDEN, "Invalid Origin").into_response())
}

/// Return the host that a request names, from the target of an HTTP/2
/// request or from the `Host` header.
pub(super) fn request_host(request: &Request) -> Option<Authority> {
    request.uri().authority().cloned().or_else(|| {
        let host = request.headers().get(header::HOST)?;
        host.to_str().ok()?.parse().ok()
    })
}

/// The hosts that a server answers for.
///
/// A web page can point its own name at the address of a local server. Its
/// requests then come from the same origin, and only the name in `Host`
/// gives them away.
pub(super) struct AllowedHosts {
    /// Whether the server listens on a loopback address, and so answers for
    /// the loopback names.
    loopback: bool,
    /// The other hosts, each a name with or without a port.
    names: Vec<String>,
}

impl AllowedHosts {
    /// Create the hosts of a server.
    pub(super) fn new(loopback: bool, names: Vec<String>) -> Self {
        Self { loopback, names }
    }

    /// Return whether the server answers for `host`. A server that does not
    /// listen on a loopback address answers for every host, unless it lists
    /// its own.
    pub(super) fn allows(&self, host: Option<&Authority>) -> bool {
        if !self.loopback && self.names.is_empty() {
            return true;
        }
        host.is_some_and(|host| {
            (self.loopback && is_loopback_host(host.host()))
                || self.names.iter().any(|name| {
                    name.eq_ignore_ascii_case(host.host())
                        || name.eq_ignore_ascii_case(host.as_str())
                })
        })
    }
}

/// Validate the Origin header of a request to `host` according to the
/// configured CORS policy.
pub(super) fn validate_origin(
    headers: &HeaderMap,
    host: Option<&Authority>,
    policy: &CorsPolicy,
) -> OriginResult {
    match policy {
        CorsPolicy::Permissive => Ok(()),
        CorsPolicy::SameOrigin => validate_same_origin(headers, host),
        CorsPolicy::AllowList(origins) => {
            let Some(origin) = headers.get(header::ORIGIN) else {
                return Ok(());
            };
            let origin = origin.to_str().map_err(|_| forbidden_origin())?;
            if origins
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(origin))
            {
                Ok(())
            } else {
                Err(forbidden_origin())
            }
        }
    }
}

/// Validate the Origin header against the request Host when present.
fn validate_same_origin(headers: &HeaderMap, host: Option<&Authority>) -> OriginResult {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return Ok(());
    };

    let origin_str = origin.to_str().map_err(|_| forbidden_origin())?;
    if origin_str == "null" {
        return Err(forbidden_origin());
    }

    let origin_url = Url::parse(origin_str).map_err(|_| forbidden_origin())?;
    if !matches!(origin_url.scheme(), "http" | "https") {
        return Err(forbidden_origin());
    }

    let authority = host.ok_or_else(forbidden_origin)?;
    let origin_host = origin_url.host_str().ok_or_else(forbidden_origin)?;
    if !origin_host.eq_ignore_ascii_case(authority.host()) {
        return Err(forbidden_origin());
    }

    if let Some(expected_port) = authority.port_u16() {
        if origin_url.port_or_known_default() != Some(expected_port) {
            return Err(forbidden_origin());
        }
    } else if origin_url.port().is_some() {
        return Err(forbidden_origin());
    }

    Ok(())
}

/// Ensure the request Content-Type is JSON.
pub(super) fn validate_json_content_type(headers: &HeaderMap) -> StdResult<(), Box<Response>> {
    let Some(content_type) = headers.get(header::CONTENT_TYPE) else {
        return Err(Box::new(
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json",
            )
                .into_response(),
        ));
    };
    let Ok(content_type) = content_type.to_str() else {
        return Err(Box::new(
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, "Invalid Content-Type").into_response(),
        ));
    };
    if content_type
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        Ok(())
    } else {
        Err(Box::new(
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json",
            )
                .into_response(),
        ))
    }
}

/// Return true if any error in the source chain is a body length-limit error.
fn is_length_limit_error(error: &(dyn StdError + 'static)) -> bool {
    let mut source: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(err) = source {
        if err.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = err.source();
    }
    false
}

/// Read the full HTTP request body with an explicit size limit.
pub(super) async fn read_json_body(body: Body) -> StdResult<bytes::Bytes, Box<Response>> {
    body::to_bytes(body, MAX_HTTP_BODY_SIZE)
        .await
        .map_err(|error| {
            let status = if is_length_limit_error(&error) {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            Box::new((status, format!("Failed to read request body: {error}")).into_response())
        })
}

/// Parse a JSON-RPC message body into a typed value. A malformed message gets
/// a JSON-RPC error, with its request ID when that is readable.
pub(super) fn parse_jsonrpc_body(body: &[u8]) -> StdResult<JSONRPCMessage, Box<Response>> {
    JSONRPCMessage::from_slice(body).map_err(|malformed| {
        Box::new(match malformed.response {
            Some(response) => (
                StatusCode::BAD_REQUEST,
                Json(JSONRPCResponse::Error(*response)),
            )
                .into_response(),
            None => unanswerable(malformed.reason),
        })
    })
}

/// Refuse a message that has no request ID with a JSON-RPC error without one.
pub(super) fn unanswerable(reason: impl Into<String>) -> Response {
    let response = JSONRPCErrorResponse {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: None,
        error: ErrorObject {
            code: INVALID_REQUEST,
            message: reason.into(),
            data: None,
        },
    };
    (StatusCode::BAD_REQUEST, Json(response)).into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn test_validate_origin_allows_same_host() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://localhost:8080"),
        );
        let host = Authority::from_static("localhost:8080");

        assert!(validate_origin(&headers, Some(&host), &CorsPolicy::SameOrigin).is_ok());
    }

    #[test]
    fn test_validate_origin_rejects_mismatch() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://example.com"),
        );
        let host = Authority::from_static("localhost:8080");

        let response = validate_origin(&headers, Some(&host), &CorsPolicy::SameOrigin).unwrap_err();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn test_permissive_policy_allows_any_origin() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://evil.com"));
        let host = Authority::from_static("localhost:8080");

        assert!(validate_origin(&headers, Some(&host), &CorsPolicy::Permissive).is_ok());
    }

    #[test]
    fn test_allow_list_policy() {
        let policy = CorsPolicy::AllowList(vec!["https://app.example.com".to_string()]);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://app.example.com"),
        );
        assert!(validate_origin(&headers, None, &policy).is_ok());

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://other.example.com"),
        );
        let response = validate_origin(&headers, None, &policy).unwrap_err();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn a_public_server_can_list_its_hosts() {
        let host = |value: &str| value.parse::<Authority>().unwrap();
        let open = AllowedHosts::new(false, Vec::new());
        assert!(open.allows(Some(&host("anything.example.com"))));
        assert!(open.allows(None));

        let listed = AllowedHosts::new(
            false,
            vec!["mcp.example.com".to_owned(), "Local.test:8080".to_owned()],
        );
        for (value, allowed) in [
            ("MCP.example.com", true),
            ("mcp.example.com:443", true),
            ("local.test:8080", true),
            ("local.test:8081", false),
            ("evil.example.com", false),
            ("localhost", false),
        ] {
            assert_eq!(listed.allows(Some(&host(value))), allowed, "{value}");
        }
        assert!(!listed.allows(None));
    }
}
