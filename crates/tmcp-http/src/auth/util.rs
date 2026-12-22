//! Shared URL, header, and HTTP helpers used across the OAuth client and
//! server code.

use reqwest::{ClientBuilder, header::HeaderValue, redirect::Policy};
use tmcp::Error;
use url::Url;

use crate::http::is_loopback_http_url;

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
