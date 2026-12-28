//! Shared URL, header, and HTTP helpers used across the OAuth client and
//! server code.

use std::{error::Error as StdError, fmt::Display, iter};

use reqwest::{ClientBuilder, Response, header::HeaderValue, redirect::Policy};
use tmcp::Error;
use url::Url;

use crate::http::is_loopback_http_url;

/// The largest response body that is read from an OAuth endpoint.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Validate that a URL uses HTTPS, permitting plain HTTP only for loopback
/// hosts.
pub fn require_https_or_loopback(url: &str, context: &str) -> Result<(), Error> {
    let parsed = Url::parse(url)
        .map_err(|e| Error::InvalidConfiguration(format!("Invalid {context}: {e}")))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_http_url(url) => Ok(()),
        "http" => Err(Error::InvalidConfiguration(format!(
            "Invalid {context}: plain HTTP is only allowed for loopback hosts"
        ))),
        scheme => Err(Error::InvalidConfiguration(format!(
            "Invalid {context}: unsupported scheme '{scheme}'"
        ))),
    }
}

/// Return the builder of an HTTP client for the OAuth endpoint `url`. It
/// follows no redirect, because the body of a repeated request would carry
/// credentials to another place, and uses no proxy for a loopback host.
pub fn http_client_builder(url: &str) -> ClientBuilder {
    let builder = reqwest::Client::builder().redirect(Policy::none());
    if is_loopback_http_url(url) {
        builder.no_proxy()
    } else {
        builder
    }
}

/// Say why a request to an OAuth endpoint failed: the error with its causes,
/// and without the URL, which can hold a credential.
pub fn failure(error: reqwest::Error) -> String {
    let error = error.without_url();
    let error: &(dyn StdError + 'static) = &error;
    let causes: Vec<_> = iter::successors(Some(error), |&error| error.source())
        .map(ToString::to_string)
        .collect();
    causes.join(": ")
}

/// Read the body of a response from an OAuth endpoint, which an error calls
/// `name`. Its size is capped, so that a misbehaving endpoint cannot exhaust
/// memory.
pub async fn read_body(mut response: Response, name: impl Display) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::Transport(format!("Failed to read {name}: {}", failure(error))))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Error::Transport(format!("{name} is too large")));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Builds an authorization header without exposing token material through logs.
pub fn bearer_header(token: &str) -> Result<HeaderValue, Error> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::Transport("Invalid authorization token".into()))?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_required_for_remote_hosts() {
        assert!(require_https_or_loopback("https://example.com/auth", "auth URL").is_ok());
        assert!(require_https_or_loopback("http://127.0.0.1:9090/auth", "auth URL").is_ok());
        assert!(require_https_or_loopback("http://localhost:9090/auth", "auth URL").is_ok());

        let err = require_https_or_loopback("http://example.com/auth", "auth URL").unwrap_err();
        assert!(err.to_string().contains("plain HTTP"));

        let err = require_https_or_loopback("ftp://example.com/auth", "auth URL").unwrap_err();
        assert!(err.to_string().contains("unsupported scheme"));
    }

    #[test]
    fn bearer_header_debug_redacts_token() {
        let header = bearer_header("secret-token").unwrap();
        let debug = format!("{header:?}");

        assert!(!debug.contains("secret-token"));
    }
}
