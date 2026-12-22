//! Integrity-protected request state for multi round-trip requests.
//!
//! A server that puts state into `requestState` gets it back from a client,
//! which may change it. The spec requires the server to protect state that
//! affects authorization or business logic, and to reject state that fails
//! verification. [`StateCodec`] seals a payload with an HMAC-SHA256 tag, an
//! expiry, the method and a digest of the params of the request, and an
//! optional principal, and opens only state that matches all of them. The
//! payload is signed, not encrypted: the client can read it.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::{Error, RequestPrincipal, Result};

/// The HMAC of the codec.
type HmacSha256 = Hmac<Sha256>;

/// The request that a sealed state belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateBinding {
    /// The method of the request.
    method: String,
    /// The SHA-256 digest of the params of the request, without `_meta`,
    /// `inputResponses`, and `requestState`, in hex.
    params_digest: String,
    /// The authenticated principal of the request, if any.
    pub principal: Option<RequestPrincipal>,
}

impl StateBinding {
    /// Bind state to a request of `method` with `params` and `principal`.
    pub fn new(
        method: &str,
        params: Option<&Map<String, Value>>,
        principal: Option<RequestPrincipal>,
    ) -> Self {
        Self {
            method: method.to_owned(),
            params_digest: params_digest(params),
            principal,
        }
    }

    /// Return the name of the principal.
    fn principal_name(&self) -> Option<&str> {
        self.principal
            .as_ref()
            .map(|principal| principal.0.as_str())
    }
}

/// Return the digest of the params of a request, without the fields that a
/// retry adds or changes. The order of the keys makes no difference.
fn params_digest(params: Option<&Map<String, Value>>) -> String {
    let mut params = params.cloned().unwrap_or_default();
    params.remove("_meta");
    params.remove("inputResponses");
    params.remove("requestState");
    let mut params = Value::Object(params);
    // A `Map` keeps the wire order when some crate of the build enables
    // `serde_json/preserve_order`.
    params.sort_all_objects();
    let encoded = serde_json::to_vec(&params).expect("JSON values encode");
    Sha256::digest(encoded)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The sealed claims of a request state.
#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    /// The method of the request.
    m: String,
    /// The params digest of the request.
    d: String,
    /// The principal of the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    p: Option<String>,
    /// The expiry, in milliseconds since the Unix epoch.
    e: u64,
    /// The payload of the server.
    s: Value,
}

/// Seals and opens request state with a secret key.
pub struct StateCodec {
    /// The secret HMAC key.
    key: [u8; 32],
}

impl StateCodec {
    /// Create a codec with a secret `key`.
    pub fn new(key: [u8; 32]) -> Self {
        Self { key }
    }

    /// Seal `payload` for the request `binding`, valid until `expiry`.
    pub fn seal(&self, binding: &StateBinding, payload: Value, expiry: SystemTime) -> String {
        let claims = Claims {
            m: binding.method.clone(),
            d: binding.params_digest.clone(),
            p: binding.principal_name().map(str::to_owned),
            e: millis(expiry),
            s: payload,
        };
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("claims encode"));
        let tag = URL_SAFE_NO_PAD.encode(self.tag(body.as_bytes()));
        format!("{body}.{tag}")
    }

    /// Open a sealed state for the request `binding` at `now`, and return
    /// its payload.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InputRejected`] when the state is malformed, its tag
    /// does not verify, it has expired, or it belongs to another method,
    /// params, or principal.
    pub fn open(&self, binding: &StateBinding, state: &str, now: SystemTime) -> Result<Value> {
        let (body, tag) = state
            .split_once('.')
            .ok_or_else(|| rejected("the request state is malformed"))?;
        let tag = URL_SAFE_NO_PAD
            .decode(tag)
            .map_err(|_| rejected("the request state is malformed"))?;
        let mut mac = self.mac();
        mac.update(body.as_bytes());
        mac.verify_slice(&tag)
            .map_err(|_| rejected("the request state does not verify"))?;
        let claims: Claims = URL_SAFE_NO_PAD
            .decode(body)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| rejected("the request state is malformed"))?;
        if millis(now) >= claims.e {
            return Err(rejected("the request state has expired"));
        }
        if claims.m != binding.method
            || claims.d != binding.params_digest
            || claims.p.as_deref() != binding.principal_name()
        {
            return Err(rejected("the request state belongs to another request"));
        }
        Ok(claims.s)
    }

    /// Return a MAC keyed with the secret key.
    fn mac(&self) -> HmacSha256 {
        HmacSha256::new_from_slice(&self.key).expect("HMAC takes a key of any length")
    }

    /// Return the tag of `body`.
    fn tag(&self, body: &[u8]) -> Vec<u8> {
        let mut mac = self.mac();
        mac.update(body);
        mac.finalize().into_bytes().to_vec()
    }
}

/// Return `time` in milliseconds since the Unix epoch.
fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

/// Return the error for state that the codec rejects.
fn rejected(reason: &str) -> Error {
    Error::InputRejected(reason.to_owned())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    /// How long the state of a test stays valid.
    const LIFETIME: Duration = Duration::from_secs(60);

    fn codec() -> StateCodec {
        StateCodec::new([7; 32])
    }

    fn principal(name: &str) -> RequestPrincipal {
        RequestPrincipal(name.to_owned())
    }

    fn binding() -> StateBinding {
        let params = json!({"name": "tool", "arguments": {"a": 1}});
        StateBinding::new("tools/call", params.as_object(), Some(principal("alice")))
    }

    #[test]
    fn state_round_trips_for_its_request() {
        let now = SystemTime::now();
        let state = codec().seal(&binding(), json!({"step": 2}), now + LIFETIME);
        assert_eq!(
            codec().open(&binding(), &state, now).unwrap(),
            json!({"step": 2})
        );
    }

    #[test]
    fn the_digest_ignores_the_retry_fields() {
        let first = json!({"name": "tool", "arguments": {"a": 1}});
        let retry = json!({
            "arguments": {"a": 1},
            "name": "tool",
            "inputResponses": {"k": {}},
            "requestState": "x",
            "_meta": {"progressToken": 1}
        });
        assert_eq!(
            params_digest(first.as_object()),
            params_digest(retry.as_object())
        );
    }

    #[test]
    fn tampered_expired_and_misbound_state_is_rejected() {
        let now = SystemTime::now();
        let state = codec().seal(&binding(), json!(1), now + LIFETIME);
        let (body, tag) = state.split_once('.').unwrap();
        let mut forged = body.to_owned();
        forged.push('A');
        assert!(
            codec()
                .open(&binding(), &format!("{forged}.{tag}"), now)
                .is_err()
        );

        assert!(codec().open(&binding(), &state, now + LIFETIME).is_err());

        let other_principal = StateBinding {
            principal: Some(principal("mallory")),
            ..binding()
        };
        assert!(codec().open(&other_principal, &state, now).is_err());
        let other_method = StateBinding {
            method: "prompts/get".to_owned(),
            ..binding()
        };
        assert!(codec().open(&other_method, &state, now).is_err());

        let other_key = StateCodec::new([8; 32]);
        assert!(other_key.open(&binding(), &state, now).is_err());
        assert!(codec().open(&binding(), "not-a-state", now).is_err());
    }
}
