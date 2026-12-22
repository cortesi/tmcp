//! One authorization code flow, the response that ends it, and a loopback
//! server that receives the response.

use std::{fmt, str::FromStr};

use axum::{
    Router,
    extract::{RawQuery, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use oauth2::{CsrfToken, PkceCodeVerifier};
use subtle::ConstantTimeEq;
use tmcp::Error;
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tracing::{debug, error};
use url::{Url, form_urlencoded};

/// The page that the browser shows after the redirect. It says nothing about
/// the response, which the client has not checked yet.
const CALLBACK_PAGE: &str = "<!DOCTYPE html>
<html>
<head><title>Authorization</title></head>
<body><p>You can close this window and return to the application.</p></body>
</html>";

/// In-flight authorization code flow state.
///
/// Created by [`OAuth2Client::begin_authorization`]; holds the PKCE verifier
/// and CSRF token for one flow. Direct the user to [`Self::auth_url`], then
/// consume the flow with [`OAuth2Client::exchange_code`].
///
/// [`OAuth2Client::begin_authorization`]: super::OAuth2Client::begin_authorization
/// [`OAuth2Client::exchange_code`]: super::OAuth2Client::exchange_code
pub struct AuthorizationFlow {
    /// Authorization URL the user must visit.
    pub(super) auth_url: Url,
    /// PKCE verifier matching the challenge embedded in the auth URL.
    pub(super) pkce_verifier: PkceCodeVerifier,
    /// Expected CSRF state value for the callback.
    pub(super) state: CsrfToken,
    /// The scopes that the flow requests.
    pub(super) scopes: Vec<String>,
    /// The issuer that the response must name, recorded with the verifier.
    pub(super) issuer: Option<String>,
    /// Whether the response must carry `iss`.
    pub(super) iss_parameter_supported: bool,
}

impl AuthorizationFlow {
    /// The authorization URL the user must visit to grant access.
    pub fn auth_url(&self) -> &Url {
        &self.auth_url
    }

    /// Return whether `callback` has the state of this flow, compared in
    /// constant time.
    fn owns(&self, callback: &AuthorizationCallback) -> bool {
        let expected = self.state.secret().as_bytes();
        callback.state.as_bytes().ct_eq(expected).into()
    }

    /// Return the authorization code of `callback`.
    ///
    /// An error response can come from anyone who knows the redirect URL, so
    /// its text counts only after the state and the issuer match.
    pub(super) fn code(&self, callback: AuthorizationCallback) -> Result<String, Error> {
        if !self.owns(&callback) {
            return Err(Error::authorization_failed("CSRF token mismatch"));
        }
        self.check_issuer(callback.iss.as_deref())?;
        callback.outcome.map_err(Error::authorization_failed)
    }

    /// Check the `iss` of an authorization response against the issuer that
    /// the flow recorded, by exact string comparison (RFC 9207 Section 2.4):
    ///
    /// - a present `iss` must equal the recorded issuer;
    /// - an absent `iss` fails when the server promises it, and else passes.
    fn check_issuer(&self, iss: Option<&str>) -> Result<(), Error> {
        match (iss, self.issuer.as_deref()) {
            (Some(iss), Some(issuer)) if iss == issuer => Ok(()),
            (Some(iss), Some(issuer)) => Err(Error::authorization_failed(format!(
                "the authorization response comes from issuer `{iss}`, not `{issuer}`"
            ))),
            (Some(iss), None) => Err(Error::InvalidConfiguration(format!(
                "the authorization response names issuer `{iss}`, but the flow recorded none: \
                 set OAuth2Config::issuer from the authorization server metadata"
            ))),
            (None, _) if self.iss_parameter_supported => Err(Error::authorization_failed(
                "the authorization response has no `iss`, which its authorization server promises",
            )),
            (None, _) => Ok(()),
        }
    }
}

/// The authorization response at the redirect URL, not yet checked.
///
/// Parse it from the URL to which the authorization server redirected the
/// browser, or from the query string of that URL.
/// [`OAuth2Client::exchange_code`] checks it against its flow.
///
/// [`OAuth2Client::exchange_code`]: super::OAuth2Client::exchange_code
#[derive(Clone, PartialEq, Eq)]
pub struct AuthorizationCallback {
    /// The `state` value, which must match the flow.
    state: String,
    /// The issuer that the authorization server named in the response
    /// (RFC 9207), when it named one.
    iss: Option<String>,
    /// The authorization code, or a description of the error.
    outcome: Result<String, String>,
}

impl AuthorizationCallback {
    /// Return the issuer that the response names, which nobody has checked
    /// yet.
    pub fn issuer(&self) -> Option<&str> {
        self.iss.as_deref()
    }
}

impl fmt::Debug for AuthorizationCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizationCallback")
            .field("iss", &self.iss)
            .field("is_error", &self.outcome.is_err())
            .finish_non_exhaustive()
    }
}

impl FromStr for AuthorizationCallback {
    type Err = Error;

    fn from_str(redirect: &str) -> Result<Self, Error> {
        let redirect = redirect.trim();
        let url = Url::parse(redirect).ok();
        let query = match &url {
            Some(url) => url.query().unwrap_or_default(),
            None => redirect.trim_start_matches('?'),
        };
        let value = |name: &str| {
            form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let missing =
            |name: &str| Error::authorization_failed(format!("the callback has no `{name}`"));
        let outcome = match (value("error"), value("error_description")) {
            (Some(error), Some(description)) => {
                Err(format!("OAuth error ({error}): {description}"))
            }
            (Some(error), None) => Err(format!("OAuth error: {error}")),
            (None, _) => Ok(value("code").ok_or_else(|| missing("code"))?),
        };
        Ok(Self {
            state: value("state").ok_or_else(|| missing("state"))?,
            iss: value("iss"),
            outcome,
        })
    }
}

/// Minimal HTTP callback server for OAuth redirects.
///
/// It listens on `127.0.0.1` from its creation until it drops, and can serve
/// several flows, one after another.
pub struct OAuth2CallbackServer {
    /// Port the listener is bound to.
    port: u16,
    /// The well-formed callbacks, in order of arrival.
    callbacks: Mutex<mpsc::UnboundedReceiver<AuthorizationCallback>>,
    /// The task that serves the listener.
    server: JoinHandle<()>,
}

impl Drop for OAuth2CallbackServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl OAuth2CallbackServer {
    /// Bind a callback server on `127.0.0.1` at the provided port. Port 0
    /// lets the OS choose one.
    pub async fn new(port: u16) -> Result<Self, Error> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|e| Error::Transport(format!("Failed to bind callback listener: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| Error::Transport(format!("Failed to inspect callback listener: {e}")))?
            .port();
        let (sender, callbacks) = mpsc::unbounded_channel();
        let router = Router::new()
            .route("/callback", get(receive_callback))
            .with_state(sender);
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                error!("The OAuth callback server failed: {error}");
            }
        });
        Ok(Self {
            port,
            callbacks: Mutex::new(callbacks),
            server,
        })
    }

    /// Bind a callback server to `127.0.0.1:0`, letting the OS choose the port.
    pub async fn bind_loopback() -> Result<Self, Error> {
        Self::new(0).await
    }

    /// Return the bound callback port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Return the redirect URL for this callback server.
    pub fn redirect_url(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// Wait for the authorization response to `flow`.
    ///
    /// Any local process can call the server, so it ignores each callback
    /// without the state of the flow. An error of the authorization server is
    /// in the callback, and [`OAuth2Client::exchange_code`] reports it. The
    /// wait has no deadline of its own.
    ///
    /// [`OAuth2Client::exchange_code`]: super::OAuth2Client::exchange_code
    pub async fn wait_for_callback(
        &self,
        flow: &AuthorizationFlow,
    ) -> Result<AuthorizationCallback, Error> {
        let mut callbacks = self.callbacks.lock().await;
        while let Some(callback) = callbacks.recv().await {
            if flow.owns(&callback) {
                return Ok(callback);
            }
            debug!("Ignoring an OAuth callback of another flow");
        }
        Err(Error::Transport("The callback server stopped".to_owned()))
    }
}

/// Receive one request to the redirect URL.
async fn receive_callback(
    State(callbacks): State<mpsc::UnboundedSender<AuthorizationCallback>>,
    RawQuery(query): RawQuery,
) -> Response {
    match query.unwrap_or_default().parse() {
        Ok(callback) => {
            callbacks.send(callback).ok();
            Html(CALLBACK_PAGE).into_response()
        }
        Err(_) => (StatusCode::BAD_REQUEST, "Not an authorization response").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flow of the issuer `issuer`, with the state `s`.
    fn flow(issuer: Option<&str>, iss_parameter_supported: bool) -> AuthorizationFlow {
        AuthorizationFlow {
            auth_url: Url::parse("https://auth.example.com/authorize").unwrap(),
            pkce_verifier: PkceCodeVerifier::new("verifier".to_owned()),
            state: CsrfToken::new("s".to_owned()),
            scopes: Vec::new(),
            issuer: issuer.map(str::to_owned),
            iss_parameter_supported,
        }
    }

    #[test]
    fn a_callback_parses_from_a_url_or_a_query() {
        let query = "code=c&state=s&iss=https%3A%2F%2Fauth.example.com";
        for redirect in [
            query.to_owned(),
            format!("?{query}"),
            format!("http://127.0.0.1:8080/callback?{query}#fragment"),
            format!(" myapp://callback?{query}\n"),
        ] {
            let callback: AuthorizationCallback = redirect.parse().unwrap();
            assert_eq!(callback.iss.as_deref(), Some("https://auth.example.com"));
            assert_eq!(callback.outcome.as_deref(), Ok("c"));
            assert!(!format!("{callback:?}").contains("\"c\""));
        }
        for redirect in ["", "code=c", "state=s", "http://127.0.0.1/callback"] {
            assert!(redirect.parse::<AuthorizationCallback>().is_err());
        }
    }

    #[test]
    fn an_error_response_counts_only_for_its_flow_and_issuer() {
        let flow = flow(Some("https://auth.example.com"), false);
        let error = |state: &str, iss: &str| {
            let query =
                format!("error=access_denied&error_description=TEXT&state={state}&iss={iss}");
            flow.code(query.parse().unwrap()).unwrap_err().to_string()
        };
        assert!(!error("other", "https://auth.example.com").contains("TEXT"));
        assert!(!error("s", "https://evil.example.com").contains("TEXT"));
        let own = error("s", "https://auth.example.com");
        assert!(
            own.contains("access_denied") && own.contains("TEXT"),
            "{own}"
        );
    }

    #[test]
    fn the_issuer_of_a_response_follows_the_rfc_9207_table() {
        let issuer = "https://auth.example.com";
        let check = |flow: AuthorizationFlow, iss: Option<&str>| flow.check_issuer(iss).is_ok();
        // Supported: a present iss must match, and an absent one fails.
        assert!(check(flow(Some(issuer), true), Some(issuer)));
        assert!(!check(
            flow(Some(issuer), true),
            Some("https://auth.example.com/")
        ));
        assert!(!check(
            flow(Some(issuer), true),
            Some("https://AUTH.example.com")
        ));
        assert!(!check(flow(Some(issuer), true), None));
        // Not supported: a present iss must still match, and an absent one
        // passes.
        assert!(check(flow(Some(issuer), false), Some(issuer)));
        assert!(!check(
            flow(Some(issuer), false),
            Some("https://evil.example.com")
        ));
        assert!(check(flow(Some(issuer), false), None));
        // A present iss with no recorded issuer fails.
        assert!(!check(flow(None, false), Some(issuer)));
        assert!(check(flow(None, false), None));
    }
}
