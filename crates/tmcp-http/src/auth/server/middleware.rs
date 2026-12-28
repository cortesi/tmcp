use std::{
    mem,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    http::{
        HeaderMap, Request, StatusCode,
        header::{AUTHORIZATION, WWW_AUTHENTICATE},
    },
    response::{IntoResponse, Response},
};
use futures::future::BoxFuture;
use tower::{Layer, Service};
use tracing::error;

use super::{
    AuthConfig, AuthError, TokenValidator, WwwAuthenticate, resolve_base_url,
    resource_metadata_relative_uri,
};

/// Tower layer that enforces bearer-token authentication.
///
/// A request without a valid token gets a 401 whose challenge names the
/// protected resource metadata and the scopes of the configuration. A
/// request with one carries its [`AuthInfo`](super::AuthInfo) as an
/// extension.
#[derive(Clone)]
pub struct BearerAuthLayer {
    /// The rules shared by the services.
    rules: Arc<Rules>,
}

/// What a request must have, and the challenge for one that does not.
struct Rules {
    /// Token validator shared across cloned services.
    validator: Arc<dyn TokenValidator>,
    /// Relative resource metadata path (e.g.
    /// `/.well-known/oauth-protected-resource/mcp`).
    resource_metadata_path: String,
    /// Fallback base URL for constructing absolute resource_metadata URIs.
    base_url: String,
    /// Whether forwarded headers may override the base URL.
    trust_forwarded_headers: bool,
    /// The scopes that a client should request, joined with spaces.
    scope: String,
}

impl Rules {
    /// Refuse a request with a 401. `invalid` says what is wrong with its
    /// token, if it has one.
    fn refuse(&self, headers: &HeaderMap, invalid: Option<&str>) -> Response {
        let base = resolve_base_url(headers, &self.base_url, self.trust_forwarded_headers);
        let mut challenge =
            WwwAuthenticate::bearer(format!("{base}{}", self.resource_metadata_path));
        if let Some(description) = invalid {
            challenge = challenge
                .error("invalid_token")
                .error_description(description);
        }
        if !self.scope.is_empty() {
            challenge = challenge.scope(&self.scope);
        }
        let mut response = StatusCode::UNAUTHORIZED.into_response();
        match challenge.header_value() {
            Ok(challenge) => {
                response.headers_mut().insert(WWW_AUTHENTICATE, challenge);
            }
            Err(error) => error!("The authorization challenge is no header value: {error}"),
        }
        response
    }
}

impl BearerAuthLayer {
    /// Create a layer that applies `config` to the endpoint at the external
    /// path `endpoint_path`, such as `/mcp`.
    pub fn new(config: &AuthConfig, endpoint_path: &str) -> Self {
        Self {
            rules: Arc::new(Rules {
                validator: config.validator.clone(),
                resource_metadata_path: resource_metadata_relative_uri(endpoint_path),
                base_url: config.base_url.clone(),
                trust_forwarded_headers: config.trust_forwarded_headers,
                scope: config.scopes_supported.join(" "),
            }),
        }
    }
}

impl<S> Layer<S> for BearerAuthLayer {
    type Service = BearerAuthMiddleware<S>;

    fn layer(&self, inner: S) -> Self::Service {
        BearerAuthMiddleware {
            inner,
            rules: Arc::clone(&self.rules),
        }
    }
}

/// Service produced by [`BearerAuthLayer`].
#[derive(Clone)]
pub struct BearerAuthMiddleware<S> {
    /// Wrapped service.
    inner: S,
    /// The rules of the layer.
    rules: Arc<Rules>,
}

impl<S, B> Service<Request<B>> for BearerAuthMiddleware<S>
where
    S: Service<Request<B>, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        // Only the service that `poll_ready` made ready can take the request,
        // so its clone stays behind.
        let clone = self.inner.clone();
        let mut inner = mem::replace(&mut self.inner, clone);
        let rules = Arc::clone(&self.rules);

        Box::pin(async move {
            let Some(token) = bearer_token(request.headers()) else {
                return Ok(rules.refuse(request.headers(), None));
            };
            let invalid = match rules.validator.validate(token).await {
                Ok(auth_info) => {
                    request.extensions_mut().insert(auth_info);
                    return inner.call(request).await;
                }
                Err(AuthError::Invalid) => "Invalid access token",
                Err(AuthError::Expired) => "Expired access token",
                Err(AuthError::Unavailable(message)) => {
                    error!("Token validation unavailable: {message}");
                    return Ok((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Token validation unavailable",
                    )
                        .into_response());
                }
            };
            Ok(rules.refuse(request.headers(), Some(invalid)))
        })
    }
}

/// Extract a bearer token from an `Authorization` header.
fn bearer_token(headers: &http::HeaderMap) -> Option<&str> {
    let authorization = headers.get(AUTHORIZATION)?;
    let authorization = authorization.to_str().ok()?;
    let (scheme, token) = authorization.split_once(' ')?;
    let token = token.trim_start_matches(' ');
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, convert::Infallible};

    use async_trait::async_trait;
    use axum::{body::Body, http::HeaderMap};
    use serde_json::Value;
    use tower::{ServiceExt, limit::ConcurrencyLimit, service_fn};

    use super::*;
    use crate::auth::server::AuthInfo;

    /// Accepts every token.
    struct AcceptAll;

    #[async_trait]
    impl TokenValidator for AcceptAll {
        async fn validate(&self, _token: &str) -> Result<AuthInfo, AuthError> {
            Ok(AuthInfo {
                subject: "user".to_owned(),
                scopes: HashSet::new(),
                audiences: Vec::new(),
                extra: Value::Null,
            })
        }
    }

    #[test]
    fn a_bearer_token_follows_one_or_more_spaces() {
        for (value, token) in [
            ("Bearer abc", Some("abc")),
            ("bearer   abc", Some("abc")),
            ("Bearer ", None),
            ("Bearer", None),
            ("Basic abc", None),
        ] {
            let headers = HeaderMap::from_iter([(AUTHORIZATION, value.parse().unwrap())]);
            assert_eq!(bearer_token(&headers), token, "{value:?}");
        }
    }

    #[tokio::test]
    async fn the_service_that_was_ready_takes_the_request() {
        let config = AuthConfig::new("https://example.com", Arc::new(AcceptAll));
        let answer = service_fn(async |_: Request<Body>| {
            Ok::<_, Infallible>(StatusCode::NO_CONTENT.into_response())
        });
        // The limit panics when a service that was not ready takes a request.
        let service = BearerAuthLayer::new(&config, "/mcp").layer(ConcurrencyLimit::new(answer, 1));
        let request = Request::post("/mcp").header(AUTHORIZATION, "Bearer token");
        let response = service
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
}
