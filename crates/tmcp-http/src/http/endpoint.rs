//! HTTP endpoint classification shared by transports and authorization clients.

use url::{Host, Url};

/// Return whether a URL is an HTTP endpoint on the local loopback interface.
pub fn is_loopback_http_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        url.host().is_some_and(|host| is_loopback(&host))
    })
}

/// Return whether a host name, as in a URL, means the local loopback
/// interface.
pub fn is_loopback_host(host: &str) -> bool {
    Host::parse(host).is_ok_and(|host| is_loopback(&host))
}

/// Return whether a parsed host means the local loopback interface.
fn is_loopback<S: AsRef<str>>(host: &Host<S>) -> bool {
    match host {
        Host::Domain(domain) => domain.as_ref().eq_ignore_ascii_case("localhost"),
        Host::Ipv4(address) => address.is_loopback(),
        Host::Ipv6(address) => address.is_loopback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_loopback_http_urls() {
        for url in [
            "http://localhost",
            "https://LOCALHOST/path",
            "http://127.0.0.1:8080/callback",
            "https://127.42.7.9/resource",
            "http://[::1]",
            "https://[::1]:9443/path",
        ] {
            assert!(is_loopback_http_url(url), "{url}");
        }

        for url in [
            "http://example.com",
            "https://192.0.2.1/path",
            "ftp://localhost/resource",
            "file://localhost/path",
            "not a url",
        ] {
            assert!(!is_loopback_http_url(url), "{url}");
        }
    }
}
