//! The Bearer challenge of a `WWW-Authenticate` header.

use std::collections::HashMap;

use http::{HeaderMap, header::WWW_AUTHENTICATE};
use tmcp::AuthChallenge;

/// One challenge of a `WWW-Authenticate` header.
struct Challenge {
    /// Authentication scheme name.
    scheme: String,
    /// Parsed key/value parameters for the scheme.
    params: HashMap<String, String>,
}

/// Return the first Bearer challenge of a response.
pub fn bearer_challenge(headers: &HeaderMap) -> Option<AuthChallenge> {
    let mut challenge = headers
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(parse_www_authenticate)
        .find(|challenge| challenge.scheme.eq_ignore_ascii_case("bearer"))?;
    Some(AuthChallenge {
        error: challenge.params.remove("error"),
        scopes: challenge
            .params
            .get("scope")
            .map(|scope| scope.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default(),
        resource_metadata: challenge.params.remove("resource_metadata"),
    })
}

/// Parse a WWW-Authenticate header value into challenges.
fn parse_www_authenticate(value: &str) -> Vec<Challenge> {
    let segments = split_authenticate_segments(value);
    let mut challenges = Vec::new();
    let mut current: Option<Challenge> = None;

    for segment in segments {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }

        if let Some((scheme, rest)) = split_scheme_segment(segment) {
            if let Some(challenge) = current.take() {
                challenges.push(challenge);
            }
            let mut params = HashMap::new();
            if let Some((key, value)) = parse_param(rest) {
                params.insert(key, value);
            }
            current = Some(Challenge {
                scheme: scheme.to_string(),
                params,
            });
            continue;
        }

        if let Some(challenge) = current.as_mut()
            && let Some((key, value)) = parse_param(segment)
        {
            challenge.params.insert(key, value);
        }
    }

    if let Some(challenge) = current {
        challenges.push(challenge);
    }

    challenges
}

/// Split a WWW-Authenticate value into comma-delimited segments.
fn split_authenticate_segments(value: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut in_quotes = false;
    let mut escape = false;
    let mut start = 0;

    for (idx, ch) in value.char_indices() {
        if escape {
            escape = false;
            continue;
        }

        match ch {
            '\\' if in_quotes => {
                escape = true;
            }
            '"' => {
                in_quotes = !in_quotes;
            }
            ',' if !in_quotes => {
                segments.push(&value[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }

    segments.push(&value[start..]);
    segments
}

/// Split the scheme token from the first parameter segment. A scheme can
/// stand without parameters.
fn split_scheme_segment(segment: &str) -> Option<(&str, &str)> {
    let trimmed = segment.trim_start();
    let mut end = None;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_whitespace() {
            end = Some(idx);
            break;
        }
        if ch == '=' {
            return None;
        }
    }

    let end = end.unwrap_or(trimmed.len());
    let scheme = trimmed[..end].trim();
    let rest = trimmed[end..].trim_start();
    if rest.starts_with('=') || scheme.is_empty() {
        return None;
    }

    Some((scheme, rest))
}

/// Parse a key/value parameter from an auth challenge segment.
fn parse_param(segment: &str) -> Option<(String, String)> {
    let trimmed = segment.trim();
    let mut parts = trimmed.splitn(2, '=');
    let key = parts.next()?.trim();
    let value = parts.next()?.trim();

    if key.is_empty() || value.is_empty() {
        return None;
    }

    let value = parse_param_value(value);
    Some((key.to_ascii_lowercase(), value))
}

/// Parse a parameter value, handling quoted strings and escapes.
fn parse_param_value(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(without_quote) = trimmed.strip_prefix('"') {
        let mut result = String::new();
        let mut escape = false;
        for ch in without_quote.chars() {
            if escape {
                result.push(ch);
                escape = false;
                continue;
            }
            match ch {
                '\\' => escape = true,
                '"' => break,
                _ => result.push(ch),
            }
        }
        result
    } else {
        trimmed
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Return the Bearer challenge of a response with `values`.
    fn challenge(values: &[&str]) -> Option<AuthChallenge> {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(WWW_AUTHENTICATE, value.parse().unwrap());
        }
        bearer_challenge(&headers)
    }

    #[test]
    fn a_bearer_challenge_is_found_among_others() {
        let expected = AuthChallenge {
            error: Some("insufficient_scope".to_owned()),
            scopes: vec!["files:read".to_owned(), "files:write".to_owned()],
            resource_metadata: Some("https://example.com/prm?a=1,2".to_owned()),
        };
        let bearer = "bearer error=\"insufficient_scope\", scope=\"files:read files:write\", \
                      resource_metadata=\"https://example.com/prm?a=1,2\"";
        assert_eq!(challenge(&[bearer]), Some(expected.clone()));
        assert_eq!(
            challenge(&[&format!("Basic realm=\"a, b\", {bearer}")]),
            Some(expected.clone())
        );
        assert_eq!(challenge(&["Negotiate", bearer]), Some(expected));
    }

    #[test]
    fn a_challenge_needs_no_parameters() {
        assert_eq!(challenge(&["Bearer"]), Some(AuthChallenge::default()));
        assert_eq!(challenge(&["Basic realm=\"x\""]), None);
        assert_eq!(challenge(&[]), None);
    }
}
