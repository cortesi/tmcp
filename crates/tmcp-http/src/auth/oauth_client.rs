//! The OAuth client: its token, the flows that get one, and the refreshes
//! that replace it.

use std::{
    fmt,
    sync::{Arc, Mutex as StdMutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use oauth2::{
    AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet,
    EndpointSet, HttpRequest, HttpResponse, PkceCodeChallenge, RedirectUrl, RefreshToken,
    RequestTokenError, Scope, StandardRevocableToken, TokenResponse, TokenUrl,
    basic::{
        BasicClient, BasicErrorResponse, BasicRevocationErrorResponse,
        BasicTokenIntrospectionResponse, BasicTokenResponse,
    },
};
use tmcp::Error;
use tokio::{
    sync::{Mutex, RwLock, watch},
    time::timeout,
};
use tracing::warn;

use super::{
    callback::{AuthorizationCallback, AuthorizationFlow},
    config::OAuth2Config,
    util::{http_client_builder, require_https_or_loopback},
};

/// Time before expiration at which tokens are proactively refreshed.
const TOKEN_REFRESH_LEEWAY: Duration = Duration::from_secs(30);

/// Default timeout bounding a token-endpoint request.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
/// OAuth2 token information.
pub struct OAuth2Token {
    /// Access token value.
    pub access_token: String,
    /// Optional refresh token value.
    pub refresh_token: Option<String>,
    /// Optional token lifetime.
    pub expires_in: Option<Duration>,
    /// Optional expiration instant.
    pub expires_at: Option<Instant>,
    /// The issuer of the authorization server that issued the token, when
    /// known. A client of a known issuer accepts only tokens that name it.
    pub issuer: Option<String>,
}

impl fmt::Debug for OAuth2Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2Token")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_in", &self.expires_in)
            .field("expires_at", &self.expires_at)
            .field("issuer", &self.issuer)
            .finish()
    }
}

impl OAuth2Token {
    /// Create a token from a durable wall-clock expiration time.
    pub fn from_system_time(
        access_token: String,
        refresh_token: Option<String>,
        expires_at: Option<SystemTime>,
    ) -> Self {
        Self::from_system_time_at(
            access_token,
            refresh_token,
            expires_at,
            Instant::now(),
            SystemTime::now(),
        )
    }

    /// Return the token bound to the authorization server `issuer`.
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuer = Some(issuer.into());
        self
    }

    /// Return the runtime expiration as a durable wall-clock time.
    pub fn system_expires_at(&self) -> Option<SystemTime> {
        self.system_expires_at_at(Instant::now(), SystemTime::now())
    }

    /// Convert wall-clock expiry using one captured clock pair.
    fn from_system_time_at(
        access_token: String,
        refresh_token: Option<String>,
        expires_at: Option<SystemTime>,
        instant_now: Instant,
        system_now: SystemTime,
    ) -> Self {
        let (expires_in, expires_at) = expires_at.map_or((None, None), |expires_at| {
            let remaining = expires_at
                .duration_since(system_now)
                .unwrap_or(Duration::ZERO);
            let remaining = if instant_now.checked_add(remaining).is_some() {
                remaining
            } else {
                Duration::ZERO
            };
            (Some(remaining), Some(instant_now + remaining))
        });
        Self {
            access_token,
            refresh_token,
            expires_in,
            expires_at,
            issuer: None,
        }
    }

    /// Convert runtime expiry using one captured clock pair.
    fn system_expires_at_at(
        &self,
        instant_now: Instant,
        system_now: SystemTime,
    ) -> Option<SystemTime> {
        let remaining = self
            .expires_at?
            .checked_duration_since(instant_now)
            .unwrap_or(Duration::ZERO);
        system_now.checked_add(remaining)
    }
}

/// Internal OAuth2 client type alias with configured endpoint states.
type ConfiguredClient = oauth2::Client<
    BasicErrorResponse,
    BasicTokenResponse,
    BasicTokenIntrospectionResponse,
    StandardRevocableToken,
    BasicRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
>;

/// Guard that holds one store's refresh exclusion until it drops.
pub type TokenStoreGuard = Box<dyn Send + Sync>;

/// Durable token storage that several OAuth clients or processes share.
///
/// Before each refresh, the client takes the store's lock and loads the stored
/// token. It saves the replacement token after the refresh, and after an
/// authorization flow that replaces a stored token.
#[async_trait]
pub trait TokenStore: Send + Sync {
    /// Excludes other refreshes of the same credential until the guard drops.
    async fn lock(&self) -> Result<TokenStoreGuard, Error>;
    /// Returns the stored token, or `None` when the credential no longer
    /// exists.
    async fn load(&self) -> Result<Option<OAuth2Token>, Error>;
    /// Saves `token`, which replaced `previous`.
    async fn save(&self, previous: &OAuth2Token, token: &OAuth2Token) -> Result<(), Error>;
}

/// The shared store's token, reconciled against the cache.
///
/// Holds the store's refresh-exclusion guard until dropped, so it must stay
/// alive through any refresh request and the `save` that follows it.
struct StoreBaseline {
    /// Refresh-exclusion guard held for the baseline's lifetime.
    _guard: TokenStoreGuard,
    /// The store's token at the time of the reconciliation.
    token: OAuth2Token,
}

/// OAuth2 client with token caching and refresh support.
pub struct OAuth2Client {
    /// OAuth2 client used for token flows.
    client: ConfiguredClient,
    /// Configuration used to build the OAuth2 client.
    config: OAuth2Config,
    /// Cached token stored behind a lock.
    token: RwLock<Option<OAuth2Token>>,
    /// Mutex serializing every token lifecycle mutation.
    lifecycle_lock: Mutex<()>,
    /// Monotonic notification of installed token revisions.
    token_revision_tx: watch::Sender<u64>,
    /// Optional shared durable store coordinating refreshes across holders.
    token_store: Option<Arc<dyn TokenStore>>,
    /// The scopes that the last completed flow requested, or those of the
    /// configuration.
    scopes: StdMutex<Vec<String>>,
    /// Timeout bounding a token-endpoint request.
    request_timeout: Duration,
}

impl OAuth2Client {
    /// Create a new OAuth2 client from configuration.
    ///
    /// The authorization, token, and redirect URLs must use HTTPS; plain HTTP
    /// is only accepted for loopback hosts (`127.0.0.1`, `::1`,
    /// `localhost`).
    pub fn new(config: OAuth2Config) -> Result<Self, Error> {
        require_https_or_loopback(&config.auth_url, "auth URL")?;
        require_https_or_loopback(&config.token_url, "token URL")?;
        require_https_or_loopback(&config.redirect_url, "redirect URL")?;

        let mut client = BasicClient::new(ClientId::new(config.client_id.clone()))
            .set_auth_uri(
                AuthUrl::new(config.auth_url.clone())
                    .map_err(|e| Error::InvalidConfiguration(format!("Invalid auth URL: {e}")))?,
            )
            .set_token_uri(
                TokenUrl::new(config.token_url.clone())
                    .map_err(|e| Error::InvalidConfiguration(format!("Invalid token URL: {e}")))?,
            )
            .set_redirect_uri(
                RedirectUrl::new(config.redirect_url.clone()).map_err(|e| {
                    Error::InvalidConfiguration(format!("Invalid redirect URL: {e}"))
                })?,
            );

        if let Some(client_secret) = config.client_secret.as_ref() {
            client = client.set_client_secret(ClientSecret::new(client_secret.clone()));
        }
        if config.client_secret_in_body {
            client = client.set_auth_type(AuthType::RequestBody);
        }

        let (token_revision_tx, _) = watch::channel(0);
        Ok(Self {
            client,
            scopes: StdMutex::new(config.scopes.clone()),
            config,
            token: RwLock::new(None),
            lifecycle_lock: Mutex::new(()),
            token_revision_tx,
            token_store: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    /// Attach a shared, durable token store.
    ///
    /// Several `OAuth2Client` instances, in this process or others, can share
    /// one stored credential through the store. Before each refresh the
    /// client locks the store and loads its token, so a refresh-token
    /// rotation performed by another holder is picked up instead of causing
    /// a redundant, conflicting refresh. Clients are put in an `Arc` after
    /// construction, so this is applied as a builder step first.
    pub fn with_token_store(mut self, store: Arc<dyn TokenStore>) -> Self {
        self.token_store = Some(store);
        self
    }

    /// Set the timeout bounding a token-endpoint request.
    ///
    /// The timeout covers the whole request, including connecting and
    /// waiting for the response. Defaults to 30 seconds.
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Return the configuration of the client, such as the issuer to which
    /// its credentials belong.
    pub fn config(&self) -> &OAuth2Config {
        &self.config
    }

    /// Return the scopes that the last completed flow requested, or those of
    /// the configuration.
    pub fn scopes(&self) -> Vec<String> {
        // The set is replaced whole, so a poisoned lock holds a valid one.
        self.scopes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Begin an authorization code flow with PKCE for the scopes of the
    /// client.
    ///
    /// Direct the user to [`AuthorizationFlow::auth_url`] and complete the
    /// flow with [`Self::exchange_code`].
    pub fn begin_authorization(&self) -> AuthorizationFlow {
        self.begin_step_up(&[])
    }

    /// Begin an authorization code flow for the scopes of the client and also
    /// for `scopes`, such as those of the challenge in an
    /// [`Error::AuthorizationFailed`].
    ///
    /// The client keeps the larger set once [`Self::exchange_code`] completes
    /// the flow. A connection that uses this client then sends the new token.
    pub fn begin_step_up(&self, scopes: &[String]) -> AuthorizationFlow {
        let mut requested = self.scopes();
        for scope in scopes {
            if !requested.contains(scope) {
                requested.push(scope.clone());
            }
        }
        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = self
            .client
            .authorize_url(CsrfToken::new_random)
            .set_pkce_challenge(pkce_challenge)
            .add_scopes(requested.iter().cloned().map(Scope::new));
        // Some providers do not know the parameter.
        if !self.config.resource.is_empty() {
            request = request.add_extra_param("resource", &self.config.resource);
        }
        let (auth_url, state) = request.url();
        AuthorizationFlow {
            auth_url,
            pkce_verifier,
            state,
            scopes: requested,
            issuer: self.config.issuer.clone(),
            iss_parameter_supported: self.config.iss_parameter_supported,
        }
    }

    /// Exchange the authorization code of a callback for a token, consuming
    /// the flow state.
    ///
    /// The callback must have the state of the flow and come from its issuer
    /// (RFC 9207). Only then does the code go to the token endpoint, or an
    /// error of the authorization server to the caller.
    pub async fn exchange_code(
        &self,
        flow: AuthorizationFlow,
        callback: AuthorizationCallback,
    ) -> Result<OAuth2Token, Error> {
        let code = flow.code(callback)?;
        let _lifecycle_guard = self.lifecycle_lock.lock().await;

        let mut request = self
            .client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(flow.pkce_verifier);
        if !self.config.resource.is_empty() {
            request = request.add_extra_param("resource", &self.config.resource);
        }
        let http_client = self.http_client()?;
        let send = |request| send_token_request(http_client.clone(), request);
        let response = self
            .token_response("Token exchange", request.request_async(&send))
            .await?;
        let token = self.token(&response, None);

        *self.scopes.lock().unwrap_or_else(PoisonError::into_inner) = flow.scopes;
        self.install_token_locked(token.clone()).await;
        if let Some(store) = &self.token_store
            && let Err(error) = replace_stored(store.as_ref(), &token).await
        {
            warn!("Failed to save the OAuth token to the shared store: {error}");
        }
        Ok(token)
    }

    /// Retrieve a valid access token, refreshing if necessary.
    pub async fn get_valid_token(&self) -> Result<String, Error> {
        let now = Instant::now();
        {
            let token_guard = self.token.read().await;
            if let Some(token) = &*token_guard
                && token_is_fresh(token, now)
            {
                return Ok(token.access_token.clone());
            }
        }

        let _lifecycle_guard = self.lifecycle_lock.lock().await;

        // Check again after obtaining the lock in case another task refreshed
        let refresh_token_opt = {
            let token_guard = self.token.read().await;
            if let Some(token) = &*token_guard {
                if token_is_fresh(token, Instant::now()) {
                    return Ok(token.access_token.clone());
                }
                token.refresh_token.clone()
            } else {
                None
            }
        };

        if let Some(store) = &self.token_store {
            let baseline = self.reconcile_with_store(store).await?;
            if token_is_fresh(&baseline.token, Instant::now()) {
                return Ok(baseline.token.access_token.clone());
            }
            let token = self.refresh_and_store(store, baseline).await?;
            return Ok(token.access_token);
        }

        if let Some(refresh_token) = refresh_token_opt {
            let token = self.request_refreshed_token(&refresh_token).await?;
            let access_token = token.access_token.clone();
            self.install_token_locked(token).await;
            Ok(access_token)
        } else {
            Err(Error::authorization_failed(
                "No valid token available".to_string(),
            ))
        }
    }

    /// Refresh the access token if the cached token still matches the caller's
    /// token.
    pub async fn refresh_access_token_if_current(
        &self,
        current_access_token: &str,
    ) -> Result<String, Error> {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        let token = self.token.read().await.clone().ok_or_else(|| {
            Error::authorization_failed("No token available for refresh".to_string())
        })?;

        if token.access_token != current_access_token {
            return Ok(token.access_token);
        }

        if let Some(store) = &self.token_store {
            let baseline = self.reconcile_with_store(store).await?;
            if baseline.token.access_token != current_access_token {
                return Ok(baseline.token.access_token.clone());
            }
            let token = self.refresh_and_store(store, baseline).await?;
            return Ok(token.access_token);
        }

        let refresh_token = token
            .refresh_token
            .ok_or_else(|| Error::authorization_failed("No refresh token available".to_string()))?;
        let token = self.request_refreshed_token(&refresh_token).await?;
        let access_token = token.access_token.clone();
        self.install_token_locked(token).await;
        Ok(access_token)
    }

    /// Refresh the currently cached token unconditionally.
    pub async fn refresh_access_token(&self) -> Result<OAuth2Token, Error> {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;

        if let Some(store) = &self.token_store {
            let baseline = self.reconcile_with_store(store).await?;
            return self.refresh_and_store(store, baseline).await;
        }

        let refresh_token = self
            .token
            .read()
            .await
            .as_ref()
            .and_then(|token| token.refresh_token.clone())
            .ok_or_else(|| Error::authorization_failed("No refresh token available".to_string()))?;
        let token = self.request_refreshed_token(&refresh_token).await?;
        self.install_token_locked(token.clone()).await;
        Ok(token)
    }

    /// Reconcile the cache against the shared store before a refresh.
    ///
    /// Locks the store, loads its token, and—when the store's access token
    /// differs from the cached one, meaning another holder already replaced
    /// it—installs the stored token in the cache. Returns the resulting
    /// baseline token together with the still-held store guard, which the
    /// caller must keep alive through any refresh request and the `save`
    /// that follows. Clears the cache and fails, without any HTTP request,
    /// when the store no longer holds the credential. Callers must already
    /// hold `lifecycle_lock`.
    async fn reconcile_with_store(
        &self,
        store: &Arc<dyn TokenStore>,
    ) -> Result<StoreBaseline, Error> {
        let guard = store.lock().await?;
        let Some(stored) = store.load().await? else {
            *self.token.write().await = None;
            return Err(Error::authorization_failed(
                "Stored OAuth credential no longer exists".to_string(),
            ));
        };
        self.check_token_issuer(&stored)?;

        let differs = match &*self.token.read().await {
            Some(cached) => cached.access_token != stored.access_token,
            None => true,
        };
        if differs {
            self.install_token_locked(stored.clone()).await;
        }

        Ok(StoreBaseline {
            _guard: guard,
            token: stored,
        })
    }

    /// Refresh from a store baseline, install the result, and save it back.
    ///
    /// The refresh uses `baseline`'s refresh token. A save failure is logged
    /// and otherwise ignored: the new token is already installed and valid,
    /// and it is up to the store owner to decide what a failed save means.
    /// Dropping `baseline` at the end releases the store guard, so the store
    /// stays locked for the whole request and the save.
    async fn refresh_and_store(
        &self,
        store: &Arc<dyn TokenStore>,
        baseline: StoreBaseline,
    ) -> Result<OAuth2Token, Error> {
        let refresh_token =
            baseline.token.refresh_token.clone().ok_or_else(|| {
                Error::authorization_failed("No refresh token available".to_string())
            })?;
        let new_token = self.request_refreshed_token(&refresh_token).await?;
        self.install_token_locked(new_token.clone()).await;
        if let Err(error) = store.save(&baseline.token, &new_token).await {
            warn!("Failed to save refreshed OAuth token to the shared store: {error}");
        }
        Ok(new_token)
    }

    /// Request a replacement token without mutating the cache.
    ///
    /// The request names no scope, so the new token keeps the scopes of the
    /// original grant.
    async fn request_refreshed_token(&self, refresh_token: &str) -> Result<OAuth2Token, Error> {
        let refresh_token_obj = RefreshToken::new(refresh_token.to_string());
        let mut request = self.client.exchange_refresh_token(&refresh_token_obj);
        if !self.config.resource.is_empty() {
            request = request.add_extra_param("resource", &self.config.resource);
        }
        let http_client = self.http_client()?;
        let send = |request| send_token_request(http_client.clone(), request);
        let response = self
            .token_response("Token refresh", request.request_async(&send))
            .await?;
        Ok(self.token(&response, Some(refresh_token)))
    }

    /// Build the HTTP client for the token endpoint.
    fn http_client(&self) -> Result<reqwest::Client, Error> {
        http_client_builder(&self.config.token_url)
            .build()
            .map_err(|error| Error::Transport(format!("Failed to create HTTP client: {error}")))
    }

    /// Wait for a response of the token endpoint, at most the request
    /// timeout. `action` names the request in an error.
    async fn token_response(
        &self,
        action: &str,
        response: impl Future<
            Output = Result<
                BasicTokenResponse,
                RequestTokenError<reqwest::Error, BasicErrorResponse>,
            >,
        >,
    ) -> Result<BasicTokenResponse, Error> {
        let response = timeout(self.request_timeout, response)
            .await
            .map_err(|_elapsed| {
                Error::authorization_failed(format!(
                    "{action} timed out after {:?}",
                    self.request_timeout
                ))
            })?;
        response.map_err(|error| {
            Error::authorization_failed(match error {
                RequestTokenError::ServerResponse(refusal) => {
                    let description = refusal.error_description().map(String::as_str);
                    format!(
                        "{action} failed: OAuth error ({}): {}",
                        refusal.error(),
                        description.unwrap_or("no description")
                    )
                }
                error => format!("{action} failed: {error}"),
            })
        })
    }

    /// Return the token of a response, which keeps `refresh_token` unless the
    /// response replaces it.
    fn token(&self, response: &BasicTokenResponse, refresh_token: Option<&str>) -> OAuth2Token {
        let expires_in = response.expires_in();
        OAuth2Token {
            access_token: response.access_token().secret().clone(),
            refresh_token: response
                .refresh_token()
                .map(|token| token.secret().as_str())
                .or(refresh_token)
                .map(str::to_owned),
            expires_in,
            expires_at: expires_in.map(|duration| Instant::now() + duration),
            issuer: self.config.issuer.clone(),
        }
    }

    /// Set the current token in the cache.
    ///
    /// # Errors
    ///
    /// Returns [`Error::AuthorizationFailed`] when the configuration has an
    /// issuer and the token does not name it: credentials bind to the
    /// authorization server that issued them, and a change of server needs a
    /// new registration. A stored token gets its issuer from
    /// [`OAuth2Token::with_issuer`].
    pub async fn set_token(&self, token: OAuth2Token) -> Result<(), Error> {
        self.check_token_issuer(&token)?;
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        self.install_token_locked(token).await;
        Ok(())
    }

    /// Refuse a token that does not name the issuer of the client.
    fn check_token_issuer(&self, token: &OAuth2Token) -> Result<(), Error> {
        let Some(issuer) = &self.config.issuer else {
            return Ok(());
        };
        if token.issuer.as_ref() == Some(issuer) {
            return Ok(());
        }
        let owner = token.issuer.as_deref().unwrap_or("(none)");
        Err(Error::authorization_failed(format!(
            "the credential belongs to issuer `{owner}`, not `{issuer}`: register with the new \
             authorization server"
        )))
    }

    /// Return the currently cached token, if one is present.
    pub async fn current_token(&self) -> Option<OAuth2Token> {
        self.token.read().await.clone()
    }

    /// Subscribe to monotonic notifications for installed token revisions.
    pub fn subscribe_token_revisions(&self) -> watch::Receiver<u64> {
        self.token_revision_tx.subscribe()
    }

    /// Install one token and publish its revision while holding the token lock.
    async fn install_token_locked(&self, token: OAuth2Token) {
        let mut current = self.token.write().await;
        *current = Some(token);
        self.token_revision_tx.send_modify(|revision| {
            *revision = revision
                .checked_add(1)
                .expect("OAuth token revision overflow");
        });
    }
}

/// Replace the token of `store` with `token`. A store without a token has no
/// credential to replace: its owner creates it.
async fn replace_stored(store: &dyn TokenStore, token: &OAuth2Token) -> Result<(), Error> {
    let _guard = store.lock().await?;
    match store.load().await? {
        Some(previous) => store.save(&previous, token).await,
        None => Ok(()),
    }
}

/// Send one request to the token endpoint.
async fn send_token_request(
    client: reqwest::Client,
    request: HttpRequest,
) -> Result<HttpResponse, reqwest::Error> {
    let response = client.execute(request.try_into()?).await?;
    let status = response.status();
    let headers = response.headers().clone();
    let mut answer = HttpResponse::new(response.bytes().await?.to_vec());
    *answer.status_mut() = status;
    *answer.headers_mut() = headers;
    Ok(answer)
}

/// Returns whether a token is usable without refreshing.
fn token_is_fresh(token: &OAuth2Token, now: Instant) -> bool {
    token
        .expires_at
        .map(|expires_at| expires_at > now + TOKEN_REFRESH_LEEWAY)
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::*;

    async fn exchanged_token_response() -> Json<Value> {
        Json(json!({
            "access_token": "exchanged-access",
            "token_type": "Bearer",
            "refresh_token": "exchanged-refresh",
            "expires_in": 3600
        }))
    }

    fn test_config() -> OAuth2Config {
        OAuth2Config {
            client_id: "client".to_owned(),
            client_secret: None,
            auth_url: "https://example.com/authorize".to_owned(),
            token_url: "https://example.com/token".to_owned(),
            redirect_url: "http://127.0.0.1/callback".to_owned(),
            resource: "https://example.com/mcp".to_owned(),
            ..OAuth2Config::default()
        }
    }

    #[test]
    fn oauth_token_debug_redacts_secrets() {
        let token = OAuth2Token {
            access_token: "secret-access".to_string(),
            refresh_token: Some("secret-refresh".to_string()),
            expires_in: Some(Duration::from_secs(60)),
            expires_at: None,
            issuer: None,
        };

        let debug = format!("{token:?}");
        assert!(!debug.contains("secret-access"));
        assert!(!debug.contains("secret-refresh"));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn oauth_token_converts_wall_clock_expiry_from_one_clock_pair() {
        let instant_now = Instant::now();
        let system_now = UNIX_EPOCH + Duration::from_secs(1_000);
        let system_expiry = system_now + Duration::from_secs(60);
        let token = OAuth2Token::from_system_time_at(
            "access".to_owned(),
            Some("refresh".to_owned()),
            Some(system_expiry),
            instant_now,
            system_now,
        );

        assert_eq!(token.expires_in, Some(Duration::from_secs(60)));
        assert_eq!(
            token.expires_at,
            Some(instant_now + Duration::from_secs(60))
        );
        assert_eq!(
            token.system_expires_at_at(instant_now, system_now),
            Some(system_expiry)
        );

        let expired = OAuth2Token::from_system_time_at(
            "access".to_owned(),
            None,
            Some(system_now - Duration::from_secs(1)),
            instant_now,
            system_now,
        );
        assert_eq!(expired.expires_in, Some(Duration::ZERO));
        assert_eq!(expired.expires_at, Some(instant_now));
        assert_eq!(
            expired.system_expires_at_at(instant_now, system_now),
            Some(system_now)
        );

        let unbounded = OAuth2Token::from_system_time_at(
            "access".to_owned(),
            None,
            None,
            instant_now,
            system_now,
        );
        assert_eq!(unbounded.expires_in, None);
        assert_eq!(unbounded.expires_at, None);
        assert_eq!(
            unbounded.system_expires_at_at(instant_now, system_now),
            None
        );
    }

    #[tokio::test]
    async fn setting_token_publishes_revision_after_installation() {
        let client = OAuth2Client::new(test_config()).unwrap();
        let mut revisions = client.subscribe_token_revisions();

        client
            .set_token(OAuth2Token {
                access_token: "access".to_owned(),
                refresh_token: Some("refresh".to_owned()),
                expires_in: None,
                expires_at: None,
                issuer: None,
            })
            .await
            .unwrap();

        revisions.changed().await.unwrap();
        assert_eq!(*revisions.borrow_and_update(), 1);
        assert_eq!(client.current_token().await.unwrap().access_token, "access");
    }

    #[tokio::test]
    async fn authorization_code_exchange_installs_one_revision() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/token", post(exchanged_token_response)),
            )
            .await
            .unwrap();
        });

        let mut config = test_config();
        config.token_url = format!("http://{addr}/token");
        let client = OAuth2Client::new(config).unwrap();
        let flow = client.begin_authorization();
        let callback = format!("code=code&state={}", flow.state.secret());
        let mut revisions = client.subscribe_token_revisions();

        let token = client
            .exchange_code(flow, callback.parse().unwrap())
            .await
            .unwrap();

        revisions.changed().await.unwrap();
        assert_eq!(*revisions.borrow_and_update(), 1);
        assert_eq!(token.access_token, "exchanged-access");
        assert_eq!(
            client
                .current_token()
                .await
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("exchanged-refresh")
        );
        server.abort();
    }

    #[test]
    fn new_rejects_plain_http_remote_urls() {
        let config = OAuth2Config {
            client_id: "client".to_string(),
            client_secret: None,
            auth_url: "http://auth.example.com/authorize".to_string(),
            token_url: "https://auth.example.com/token".to_string(),
            redirect_url: "http://127.0.0.1:8080/callback".to_string(),
            resource: "https://mcp.example.com".to_string(),
            ..OAuth2Config::default()
        };

        let err = OAuth2Client::new(config).map(|_| ()).unwrap_err();
        assert!(err.to_string().contains("auth URL"));
    }

    #[tokio::test]
    async fn tokens_bind_to_their_issuer() {
        let mut config = test_config();
        config.issuer = Some("https://auth.example.com".to_owned());
        let client = OAuth2Client::new(config).unwrap();
        let token = OAuth2Token::from_system_time("access".to_owned(), None, None);
        client
            .set_token(token.clone().with_issuer("https://auth.example.com"))
            .await
            .unwrap();
        for foreign in [
            token.clone(),
            token.with_issuer("https://other.example.com"),
        ] {
            let error = client.set_token(foreign).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("register with the new authorization server")
            );
        }
    }
}
