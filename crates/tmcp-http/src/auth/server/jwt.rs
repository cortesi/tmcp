use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use jsonwebtoken::{
    Algorithm, AlgorithmFamily, DecodingKey, Validation, decode, decode_header,
    errors::{Error as JwtError, ErrorKind},
    jwk::{Jwk, JwkSet},
};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use tmcp::Error;
use tokio::{sync::Mutex, time::Instant};
use tracing::{debug, warn};

use super::{
    AuthError, AuthInfo, DEFAULT_JWKS_CACHE_TTL, TokenValidator, extra_claims, parse_scope_set,
};
use crate::auth::util::{failure, http_client_builder, read_body, require_https_or_loopback};

/// Validates JWT bearer tokens using a local JWK set or a remote JWKS endpoint.
pub struct JwtValidator {
    /// Expected issuer.
    issuer: String,
    /// Accepted audiences.
    audiences: Vec<String>,
    /// JWK source.
    source: JwkSource,
    /// Cached JWKS lifetime.
    cache_ttl: Duration,
    /// Minimum interval between forced refreshes caused by unknown key ids.
    unknown_kid_refresh_cooldown: Duration,
    /// Clock-skew leeway applied to time-based claims.
    leeway: Duration,
    /// What the fetches of a remote source brought.
    cache: Mutex<JwksCache>,
    /// Serializes refreshes so concurrent misses do not stampede.
    refresh_lock: Mutex<()>,
}

/// Source for verification keys.
enum JwkSource {
    /// Fetch keys from a remote JWKS endpoint.
    Remote {
        /// The URL of the endpoint.
        url: String,
        /// The HTTP client of the fetches.
        client: Client,
    },
    /// Use a fixed in-memory key set.
    Static(Arc<JwkSet>),
}

/// Cached key set state.
#[derive(Default)]
struct JwksCache {
    /// The keys of the last successful fetch, and its time.
    keys: Option<(Instant, Arc<JwkSet>)>,
    /// Last time an unknown `kid` triggered a forced refresh.
    last_unknown_kid_refresh: Option<Instant>,
    /// The time of the last fetch, if it failed.
    failed_at: Option<Instant>,
}

/// A JWKS document whose keys can be of any kind.
#[derive(Deserialize)]
struct JwksDocument {
    /// The keys.
    keys: Vec<Value>,
}

/// Timeout of one JWKS fetch.
const JWKS_TIMEOUT: Duration = Duration::from_secs(10);

/// How long expired keys stay in use while the endpoint fails, so that the end
/// of a withdrawn key does not depend on the endpoint.
const JWKS_STALE_LIMIT: Duration = Duration::from_secs(60 * 60);

/// How long a failed fetch keeps the validator from the next one.
const JWKS_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Default cooldown between forced unknown-`kid` refreshes.
const DEFAULT_UNKNOWN_KID_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

/// Default clock-skew leeway for time-based claim validation.
const DEFAULT_LEEWAY: Duration = Duration::from_secs(60);

impl JwtValidator {
    /// Create a validator that fetches and caches keys from a JWKS endpoint.
    ///
    /// The JWKS URL must use HTTPS; plain HTTP is only accepted for loopback
    /// hosts.
    pub fn new(
        issuer: impl Into<String>,
        audiences: impl IntoIterator<Item = impl Into<String>>,
        jwks_url: impl Into<String>,
    ) -> Result<Self, Error> {
        let jwks_url = jwks_url.into();
        require_https_or_loopback(&jwks_url, "JWKS URL")?;
        let client = http_client_builder(&jwks_url)
            .timeout(JWKS_TIMEOUT)
            .build()
            .map_err(|error| Error::Transport(format!("Failed to create HTTP client: {error}")))?;
        let source = JwkSource::Remote {
            url: jwks_url,
            client,
        };
        Ok(Self::with_source(issuer, audiences, source))
    }

    /// Create a validator backed by a pre-loaded JWK set.
    pub fn from_jwk_set(
        issuer: impl Into<String>,
        audiences: impl IntoIterator<Item = impl Into<String>>,
        jwk_set: JwkSet,
    ) -> Self {
        Self::with_source(issuer, audiences, JwkSource::Static(Arc::new(jwk_set)))
    }

    /// Create a validator with the default settings.
    fn with_source(
        issuer: impl Into<String>,
        audiences: impl IntoIterator<Item = impl Into<String>>,
        source: JwkSource,
    ) -> Self {
        Self {
            issuer: issuer.into(),
            audiences: audiences.into_iter().map(Into::into).collect(),
            source,
            cache_ttl: DEFAULT_JWKS_CACHE_TTL,
            unknown_kid_refresh_cooldown: DEFAULT_UNKNOWN_KID_REFRESH_COOLDOWN,
            leeway: DEFAULT_LEEWAY,
            cache: Mutex::default(),
            refresh_lock: Mutex::new(()),
        }
    }

    /// Override the JWKS cache TTL. While the endpoint fails, the validator
    /// goes on with the keys that it has for one more hour.
    pub fn with_cache_ttl(mut self, cache_ttl: Duration) -> Self {
        self.cache_ttl = cache_ttl;
        self
    }

    /// Override the clock-skew leeway applied to `exp` and `nbf` validation
    /// (default: 60 seconds).
    pub fn with_leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }

    /// Override the minimum interval between unknown-`kid` forced JWKS
    /// refreshes.
    pub fn with_unknown_kid_refresh_cooldown(
        mut self,
        unknown_kid_refresh_cooldown: Duration,
    ) -> Self {
        self.unknown_kid_refresh_cooldown = unknown_kid_refresh_cooldown;
        self
    }

    /// Load the current JWK set, refreshing the cache when required.
    async fn load_jwk_set(&self) -> Result<Arc<JwkSet>, AuthError> {
        let (url, client) = match &self.source {
            JwkSource::Static(jwk_set) => return Ok(Arc::clone(jwk_set)),
            JwkSource::Remote { url, client } => (url, client),
        };
        if let Some(jwk_set) = self.fresh_jwk_set().await {
            return Ok(jwk_set);
        }
        let expired = self
            .cache
            .lock()
            .await
            .keys
            .clone()
            .filter(|(at, _)| at.elapsed() < self.cache_ttl.saturating_add(JWKS_STALE_LIMIT));
        let _refresh_guard = match &expired {
            // One request refreshes the keys, and the others do not wait.
            Some((_, jwk_set)) => match self.refresh_lock.try_lock() {
                Ok(guard) => guard,
                Err(_) => return Ok(Arc::clone(jwk_set)),
            },
            None => self.refresh_lock.lock().await,
        };
        if let Some(jwk_set) = self.fresh_jwk_set().await {
            return Ok(jwk_set);
        }
        match (self.refresh(url, client, None).await, expired) {
            (Err(_), Some((_, jwk_set))) => Ok(jwk_set),
            (refreshed, _) => refreshed,
        }
    }

    /// Return the cached JWK set if it is still fresh.
    async fn fresh_jwk_set(&self) -> Option<Arc<JwkSet>> {
        let cache = self.cache.lock().await;
        let (fetched_at, jwk_set) = cache.keys.as_ref()?;
        (fetched_at.elapsed() < self.cache_ttl).then(|| Arc::clone(jwk_set))
    }

    /// Fetch and cache a remote JWK set, unless the last fetch has just
    /// failed. The caller holds the refresh lock.
    async fn refresh(
        &self,
        url: &str,
        client: &Client,
        last_unknown_kid_refresh: Option<Instant>,
    ) -> Result<Arc<JwkSet>, AuthError> {
        let failed_at = self.cache.lock().await.failed_at;
        if failed_at.is_some_and(|at| at.elapsed() < JWKS_RETRY_INTERVAL) {
            return Err(AuthError::Unavailable(
                "The last JWKS fetch failed".to_owned(),
            ));
        }
        let fetched = fetch_jwk_set(url, client).await.map(Arc::new);
        let mut cache = self.cache.lock().await;
        match &fetched {
            Ok(jwk_set) => {
                *cache = JwksCache {
                    keys: Some((Instant::now(), Arc::clone(jwk_set))),
                    last_unknown_kid_refresh,
                    failed_at: None,
                };
            }
            Err(error) => {
                warn!("{error}");
                cache.failed_at = Some(Instant::now());
            }
        }
        fetched
    }

    /// Select the verification key for a JWT header.
    async fn select_jwk(&self, token_kid: Option<&str>) -> Result<Jwk, AuthError> {
        let jwk_set = self.load_jwk_set().await?;
        match token_kid {
            Some(kid) => {
                if let Some(jwk) = jwk_set.find(kid) {
                    return Ok(jwk.clone());
                }

                let jwk_set = self.refresh_unknown_kid(kid).await?;
                jwk_set.find(kid).cloned().ok_or(AuthError::Invalid)
            }
            None if jwk_set.keys.len() == 1 => Ok(jwk_set.keys[0].clone()),
            None => Err(AuthError::Invalid),
        }
    }

    /// Refresh the remote JWK set for an unknown `kid`, subject to a cooldown.
    async fn refresh_unknown_kid(&self, kid: &str) -> Result<Arc<JwkSet>, AuthError> {
        match &self.source {
            JwkSource::Static(jwk_set) => Ok(Arc::clone(jwk_set)),
            JwkSource::Remote { url, client } => {
                let _refresh_guard = self.refresh_lock.lock().await;

                let cache = self.cache.lock().await;
                if let Some((_, jwk_set)) = &cache.keys
                    && (jwk_set.find(kid).is_some()
                        || cache
                            .last_unknown_kid_refresh
                            .is_some_and(|last| last.elapsed() < self.unknown_kid_refresh_cooldown))
                {
                    return Ok(Arc::clone(jwk_set));
                }
                drop(cache);

                self.refresh(url, client, Some(Instant::now())).await
            }
        }
    }

    /// Build validation rules permitting only the provided signing algorithms.
    fn validation(&self, algorithms: Vec<Algorithm>) -> Validation {
        let mut validation = Validation::default();
        validation.algorithms = algorithms;
        validation.leeway = self.leeway.as_secs();
        validation.validate_nbf = true;
        validation.set_audience(&self.audiences);
        validation.set_issuer(&[&self.issuer]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation
    }

    /// Convert decoded claims into the public auth context.
    fn auth_info_from_claims(claims: Value) -> Result<AuthInfo, AuthError> {
        let Value::Object(claims) = claims else {
            return Err(AuthError::Invalid);
        };
        let claims: HashMap<String, Value> = claims.into_iter().collect();

        let subject = claims
            .get("sub")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or(AuthError::Invalid)?;
        let audiences = audiences_from_claims(&claims)?;
        let scopes = scopes_from_claims(&claims);
        let extra = extra_claims(claims);

        Ok(AuthInfo {
            subject,
            scopes,
            audiences,
            extra,
        })
    }
}

#[async_trait::async_trait]
impl TokenValidator for JwtValidator {
    async fn validate(&self, token: &str) -> Result<AuthInfo, AuthError> {
        let header = decode_header(token).map_err(|error| map_jwt_error(&error))?;
        let jwk = self.select_jwk(header.kid.as_deref()).await?;
        let decoding_key = DecodingKey::from_jwk(&jwk)
            .map_err(|error| AuthError::Unavailable(format!("Invalid JWK: {error}")))?;
        let validation = self.validation(permitted_algorithms(&jwk, &decoding_key)?);
        let claims = decode::<Value>(token, &decoding_key, &validation)
            .map_err(|error| map_jwt_error(&error))?
            .claims;
        Self::auth_info_from_claims(claims)
    }
}

/// Fetch a JWK set, without the keys that the validator cannot read: a set can
/// hold keys of any kind, for other uses.
async fn fetch_jwk_set(url: &str, client: &Client) -> Result<JwkSet, AuthError> {
    let response = client.get(url).send().await.map_err(|error| {
        AuthError::Unavailable(format!("Failed to fetch JWKS: {}", failure(error)))
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(AuthError::Unavailable(format!(
            "JWKS endpoint returned {status}",
        )));
    }

    let body = read_body(response, "the JWKS response")
        .await
        .map_err(|error| AuthError::Unavailable(error.to_string()))?;
    let document: JwksDocument = serde_json::from_slice(&body)
        .map_err(|error| AuthError::Unavailable(format!("Invalid JWKS response: {error}")))?;
    let usable = document.keys.into_iter().filter_map(|key| {
        serde_json::from_value(key)
            .inspect_err(|error| debug!("Ignoring a key of the JWKS: {error}"))
            .ok()
    });
    Ok(JwkSet {
        keys: usable.collect(),
    })
}

/// Derive the signing algorithms permitted for a verification key.
///
/// The token header's `alg` is never trusted: when the JWK declares a key
/// algorithm, only that algorithm is permitted; otherwise the algorithms of
/// its asymmetric key family are.
fn permitted_algorithms(jwk: &Jwk, key: &DecodingKey) -> Result<Vec<Algorithm>, AuthError> {
    match jwk.common.key_algorithm {
        Some(key_algorithm) => {
            let algorithm = Algorithm::from_str(&key_algorithm.to_string()).map_err(|_| {
                AuthError::Unavailable(format!(
                    "JWK declares unsupported algorithm: {key_algorithm}"
                ))
            })?;
            Ok(vec![algorithm])
        }
        None => match key.family() {
            AlgorithmFamily::Hmac => Err(AuthError::Invalid),
            family => Ok(family.algorithms().to_vec()),
        },
    }
}

/// Parse audiences from a decoded claim map.
fn audiences_from_claims(claims: &HashMap<String, Value>) -> Result<Vec<String>, AuthError> {
    let Some(value) = claims.get("aud") else {
        return Err(AuthError::Invalid);
    };
    match value {
        Value::String(audience) => Ok(vec![audience.clone()]),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(ToOwned::to_owned)
                    .ok_or(AuthError::Invalid)
            })
            .collect(),
        _ => Err(AuthError::Invalid),
    }
}

/// Parse granted scopes from standard scope claims.
fn scopes_from_claims(claims: &HashMap<String, Value>) -> HashSet<String> {
    let mut scopes = HashSet::new();
    if let Some(Value::String(scope)) = claims.get("scope") {
        scopes.extend(parse_scope_set(scope));
    }
    if let Some(scp) = claims.get("scp") {
        match scp {
            Value::String(scope) => {
                scopes.extend(parse_scope_set(scope));
            }
            Value::Array(values) => {
                scopes.extend(
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned),
                );
            }
            _ => {}
        }
    }
    scopes
}

/// Map a `jsonwebtoken` error into the public auth error type.
fn map_jwt_error(error: &JwtError) -> AuthError {
    match error.kind() {
        ErrorKind::ExpiredSignature => AuthError::Expired,
        ErrorKind::Base64(_)
        | ErrorKind::InvalidAlgorithm
        | ErrorKind::InvalidAudience
        | ErrorKind::InvalidClaimFormat(_)
        | ErrorKind::InvalidIssuer
        | ErrorKind::InvalidKeyFormat
        | ErrorKind::InvalidSignature
        | ErrorKind::InvalidSubject
        | ErrorKind::InvalidToken
        | ErrorKind::Json(_)
        | ErrorKind::MissingAlgorithm
        | ErrorKind::MissingRequiredClaim(_)
        | ErrorKind::Utf8(_)
        | ErrorKind::ImmatureSignature
        | ErrorKind::InvalidAlgorithmName => AuthError::Invalid,
        ErrorKind::InvalidEcdsaKey
        | ErrorKind::InvalidEddsaKey
        | ErrorKind::InvalidRsaKey(_)
        | ErrorKind::Provider(_)
        | ErrorKind::RsaFailedSigning
        | ErrorKind::Signing(_) => AuthError::Unavailable(error.to_string()),
        _ => AuthError::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
    use jsonwebtoken::{
        Algorithm, EncodingKey, Header, encode,
        jwk::{Jwk, KeyAlgorithm},
    };
    use serde_json::json;
    use tokio::{
        net::TcpListener,
        time::{self, timeout},
    };

    use super::*;

    const TEST_RSA_PEM: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/test_data/rsa_test_key.pem"
    ));

    #[derive(Clone)]
    struct JwksState {
        requests: Arc<AtomicUsize>,
        first: JwkSet,
        second: JwkSet,
    }

    async fn jwks_handler(State(state): State<JwksState>) -> Json<JwkSet> {
        let call = state.requests.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Json(state.first)
        } else {
            Json(state.second)
        }
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn signing_key(kid: &str) -> (EncodingKey, JwkSet) {
        let encoding_key = EncodingKey::from_rsa_pem(TEST_RSA_PEM.as_bytes()).unwrap();
        let mut jwk = Jwk::from_encoding_key(&encoding_key, Algorithm::RS256).unwrap();
        jwk.common.key_id = Some(kid.to_string());
        jwk.common.key_algorithm = Some(KeyAlgorithm::RS256);
        (encoding_key, JwkSet { keys: vec![jwk] })
    }

    fn token(key: &EncodingKey, kid: &str, exp: u64, aud: &Value, scope: &str) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_string());
        encode(
            &header,
            &serde_json::json!({
                "sub": "user-123",
                "iss": "https://issuer.example.com",
                "aud": aud.clone(),
                "exp": exp,
                "scope": scope,
                "role": "admin",
            }),
            key,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn validates_static_jwk_set_tokens() {
        let (encoding_key, jwk_set) = signing_key("kid-1");
        let validator = JwtValidator::from_jwk_set("https://issuer.example.com", ["tmcp"], jwk_set);

        let auth = validator
            .validate(&token(
                &encoding_key,
                "kid-1",
                now() + 300,
                &Value::String("tmcp".to_string()),
                "tools:call resources:read",
            ))
            .await
            .unwrap();

        assert_eq!(auth.subject, "user-123");
        assert_eq!(auth.audiences, vec!["tmcp".to_string()]);
        assert!(auth.has_all_scopes(&["tools:call", "resources:read"]));
        assert_eq!(auth.extra["role"], "admin");
    }

    #[tokio::test]
    async fn rejects_expired_tokens() {
        let (encoding_key, jwk_set) = signing_key("kid-1");
        let validator = JwtValidator::from_jwk_set("https://issuer.example.com", ["tmcp"], jwk_set)
            .with_cache_ttl(Duration::from_secs(1))
            .with_leeway(Duration::ZERO);

        let error = validator
            .validate(&token(
                &encoding_key,
                "kid-1",
                now() - 1,
                &Value::Array(vec![Value::String("tmcp".to_string())]),
                "tools:call",
            ))
            .await
            .unwrap_err();

        assert!(matches!(error, AuthError::Expired));
    }

    #[tokio::test]
    async fn leeway_tolerates_recently_expired_tokens() {
        let (encoding_key, jwk_set) = signing_key("kid-1");
        let validator = JwtValidator::from_jwk_set("https://issuer.example.com", ["tmcp"], jwk_set);

        let auth = validator
            .validate(&token(
                &encoding_key,
                "kid-1",
                now() - 10,
                &Value::String("tmcp".to_string()),
                "tools:call",
            ))
            .await
            .unwrap();

        assert_eq!(auth.subject, "user-123");
    }

    #[tokio::test]
    async fn rejects_tokens_signed_with_unexpected_algorithm() {
        let (encoding_key, jwk_set) = signing_key("kid-1");
        let validator = JwtValidator::from_jwk_set("https://issuer.example.com", ["tmcp"], jwk_set);

        // The JWK declares RS256; a PS256-signed token must be rejected even
        // though the RSA key itself could verify it.
        let mut header = Header::new(Algorithm::PS256);
        header.kid = Some("kid-1".to_string());
        let token = encode(
            &header,
            &serde_json::json!({
                "sub": "user-123",
                "iss": "https://issuer.example.com",
                "aud": "tmcp",
                "exp": now() + 300,
            }),
            &encoding_key,
        )
        .unwrap();

        let error = validator.validate(&token).await.unwrap_err();
        assert!(matches!(error, AuthError::Invalid));
    }

    #[tokio::test]
    async fn rejects_tokens_not_yet_valid() {
        let (encoding_key, jwk_set) = signing_key("kid-1");
        let validator = JwtValidator::from_jwk_set("https://issuer.example.com", ["tmcp"], jwk_set);

        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("kid-1".to_string());
        let token = encode(
            &header,
            &serde_json::json!({
                "sub": "user-123",
                "iss": "https://issuer.example.com",
                "aud": "tmcp",
                "exp": now() + 600,
                "nbf": now() + 300,
            }),
            &encoding_key,
        )
        .unwrap();

        let error = validator.validate(&token).await.unwrap_err();
        assert!(matches!(error, AuthError::Invalid));
    }

    #[test]
    fn new_rejects_plain_http_jwks_urls() {
        let result = JwtValidator::new(
            "https://issuer.example.com",
            ["tmcp"],
            "http://issuer.example.com/jwks",
        );
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn refetches_jwks_when_kid_is_unknown() {
        let (first_key, first_set) = signing_key("kid-1");
        let (second_key, second_set) = signing_key("kid-2");
        let requests = Arc::new(AtomicUsize::new(0));

        let router = Router::new()
            .route("/jwks", get(jwks_handler))
            .with_state(JwksState {
                requests: requests.clone(),
                first: first_set,
                second: second_set.clone(),
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let validator = JwtValidator::new(
            "https://issuer.example.com",
            ["tmcp"],
            format!("http://{addr}/jwks"),
        )
        .unwrap()
        .with_cache_ttl(Duration::from_secs(300));

        let auth = validator
            .validate(&token(
                &second_key,
                "kid-2",
                now() + 300,
                &Value::String("tmcp".to_string()),
                "tools:call",
            ))
            .await
            .unwrap();

        assert_eq!(auth.subject, "user-123");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let _ = first_key;
    }

    #[tokio::test]
    async fn unknown_kid_refresh_is_rate_limited() {
        let (_first_key, first_set) = signing_key("kid-1");
        let (_second_key, second_set) = signing_key("kid-2");
        let requests = Arc::new(AtomicUsize::new(0));

        let router = Router::new()
            .route("/jwks", get(jwks_handler))
            .with_state(JwksState {
                requests: requests.clone(),
                first: first_set,
                second: second_set,
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let validator = JwtValidator::new(
            "https://issuer.example.com",
            ["tmcp"],
            format!("http://{addr}/jwks"),
        )
        .unwrap()
        .with_unknown_kid_refresh_cooldown(Duration::from_secs(60));

        let first_error = validator
            .validate(&token(
                &signing_key("kid-3").0,
                "kid-3",
                now() + 300,
                &Value::String("tmcp".to_string()),
                "tools:call",
            ))
            .await
            .unwrap_err();
        assert!(matches!(first_error, AuthError::Invalid));
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        let second_error = validator
            .validate(&token(
                &signing_key("kid-4").0,
                "kid-4",
                now() + 300,
                &Value::String("tmcp".to_string()),
                "tools:call",
            ))
            .await
            .unwrap_err();
        assert!(matches!(second_error, AuthError::Invalid));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    /// Serve `answer(n)` as the JWKS document of the fetch `n`, and return a
    /// validator that fetches it with the number of fetches.
    async fn jwks_server(
        answer: impl Fn(usize) -> Result<Json<Value>, StatusCode> + Clone + Send + Sync + 'static,
    ) -> (JwtValidator, Arc<AtomicUsize>) {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let answer = async move || answer(counter.fetch_add(1, Ordering::SeqCst));
        let router = Router::new().route("/jwks", get(answer));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/jwks", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let validator = JwtValidator::new("https://issuer.example.com", ["tmcp"], url).unwrap();
        (validator, requests)
    }

    /// Return a valid token that names the key `kid`.
    fn valid_token(key: &EncodingKey, kid: &str) -> String {
        token(key, kid, now() + 300, &Value::from("tmcp"), "tools:call")
    }

    #[tokio::test]
    async fn a_key_without_an_algorithm_verifies() {
        let (key, mut set) = signing_key("kid-1");
        set.keys[0].common.key_algorithm = None;
        let validator = JwtValidator::from_jwk_set("https://issuer.example.com", ["tmcp"], set);
        validator
            .validate(&valid_token(&key, "kid-1"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_unknown_kind_of_key_does_not_spoil_the_set() {
        let (key, set) = signing_key("kid-1");
        let mut document = serde_json::to_value(&set).unwrap();
        let unknown = json!({"kty": "AKP", "kid": "pq", "alg": "ML-DSA-65", "pub": "AAAA"});
        document["keys"].as_array_mut().unwrap().insert(0, unknown);
        let (validator, _) = jwks_server(move |_| Ok(Json(document.clone()))).await;
        validator
            .validate(&valid_token(&key, "kid-1"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_key_set_has_a_size_limit() {
        let (key, set) = signing_key("kid-1");
        let mut document = serde_json::to_value(&set).unwrap();
        document["padding"] = "x".repeat(2 * 1024 * 1024).into();
        let (validator, _) = jwks_server(move |_| Ok(Json(document.clone()))).await;
        let error = validator
            .validate(&valid_token(&key, "kid-1"))
            .await
            .unwrap_err();
        let AuthError::Unavailable(message) = error else {
            panic!("expected an unavailable key set: {error:?}");
        };
        assert!(message.contains("too large"), "{message}");
    }

    #[tokio::test]
    async fn a_failing_endpoint_gets_few_fetches_and_the_known_keys_stay() {
        let (key, set) = signing_key("kid-1");
        let document = serde_json::to_value(&set).unwrap();
        for ttl in [Duration::ZERO, Duration::from_secs(300)] {
            let document = document.clone();
            let (validator, requests) = jwks_server(move |fetch| match fetch {
                0 => Ok(Json(document.clone())),
                _ => Err(StatusCode::BAD_GATEWAY),
            })
            .await;
            let validator = validator.with_cache_ttl(ttl);
            for round in 0..5 {
                validator
                    .validate(&valid_token(&key, "kid-1"))
                    .await
                    .unwrap();
                let unknown = valid_token(&key, &format!("unknown-{round}"));
                let error = validator.validate(&unknown).await.unwrap_err();
                assert!(matches!(error, AuthError::Unavailable(_)), "{error:?}");
            }
            assert_eq!(requests.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test]
    async fn a_long_failure_of_the_endpoint_ends_the_use_of_the_known_keys() {
        let (key, set) = signing_key("kid-1");
        let document = serde_json::to_value(&set).unwrap();
        let (validator, _) = jwks_server(move |fetch| match fetch {
            0 => Ok(Json(document.clone())),
            _ => Err(StatusCode::BAD_GATEWAY),
        })
        .await;
        let token = valid_token(&key, "kid-1");
        validator.validate(&token).await.unwrap();

        time::pause();
        time::advance(DEFAULT_JWKS_CACHE_TTL + JWKS_STALE_LIMIT - Duration::from_secs(1)).await;
        validator.validate(&token).await.unwrap();
        time::advance(Duration::from_secs(1)).await;
        let error = validator.validate(&token).await.unwrap_err();
        assert!(matches!(error, AuthError::Unavailable(_)), "{error:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_endpoint_does_not_hold_a_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/jwks", listener.local_addr().unwrap());
        let validator = JwtValidator::new("https://issuer.example.com", ["tmcp"], url).unwrap();
        let (key, _) = signing_key("kid-1");
        let error = timeout(
            Duration::from_secs(60),
            validator.validate(&valid_token(&key, "kid-1")),
        )
        .await
        .expect("the fetch has a limit")
        .unwrap_err();
        assert!(matches!(error, AuthError::Unavailable(_)), "{error:?}");
    }
}
