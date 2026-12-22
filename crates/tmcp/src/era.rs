//! Era routing of a server connection: classify each request as legacy or
//! modern, validate a modern request, and keep the state of a legacy
//! connection.

use std::sync::Mutex;

use crate::{
    Error, Result,
    schema::{
        ClientCapabilities, Era, Implementation, JSONRPCRequest, LoggingLevel, ProtocolVersion,
        RequestMeta, ServerCapabilities, SupportedProtocolVersions, legacy::is_legacy_method,
    },
};

/// The protocol context of one request: its version and the client
/// capabilities and identity that apply to it.
///
/// A modern request carries these in its `_meta`. A request on a legacy
/// connection takes them from the `initialize` handshake.
#[derive(Debug, Clone)]
pub struct RequestContext {
    /// The protocol version of the request.
    pub protocol_version: ProtocolVersion,
    /// The capabilities that the client declared for the request.
    pub client_capabilities: ClientCapabilities,
    /// The client software, self-reported, when the client named it.
    pub client_info: Option<Implementation>,
    /// The lowest log level that the server may emit for the request. A
    /// modern request without it receives no log messages.
    pub log_level: Option<LoggingLevel>,
}

impl RequestContext {
    /// Create the context of a modern request of `protocol_version`, with
    /// `client_capabilities`.
    pub fn modern(
        protocol_version: ProtocolVersion,
        client_capabilities: ClientCapabilities,
    ) -> Self {
        Self {
            protocol_version,
            client_capabilities,
            client_info: None,
            log_level: None,
        }
    }

    /// Return the era of the request.
    pub fn era(&self) -> Era {
        self.protocol_version.era()
    }

    /// Return the context of a modern request from its `_meta`, or `None`
    /// when the request carries no modern protocol version.
    pub fn from_meta(meta: &RequestMeta) -> Option<Result<Self>> {
        let protocol_version = meta.protocol_version.clone()?;
        let Some(client_capabilities) = meta.client_capabilities.as_deref().cloned() else {
            return Some(Err(Error::InvalidParams(
                "a modern request needs io.modelcontextprotocol/clientCapabilities in _meta"
                    .to_owned(),
            )));
        };
        Some(Ok(Self {
            protocol_version,
            client_capabilities,
            client_info: meta.client_info.as_deref().cloned(),
            log_level: meta.log_level,
        }))
    }
}

/// The state of a legacy connection, from its `initialize` handshake.
#[derive(Debug)]
pub struct LegacySession {
    /// The negotiated protocol version.
    pub protocol_version: ProtocolVersion,
    /// The capabilities that the client declared.
    pub client_capabilities: ClientCapabilities,
    /// The client software.
    pub client_info: Implementation,
    /// The capabilities that the server advertised, which gate the
    /// notifications of the connection.
    pub server_capabilities: ServerCapabilities,
    /// The level that the client set with `logging/setLevel`.
    pub log_level: Mutex<Option<LoggingLevel>>,
}

impl LegacySession {
    /// Return the request context of a request on this connection.
    pub fn request_context(&self) -> RequestContext {
        RequestContext {
            protocol_version: self.protocol_version.clone(),
            client_capabilities: self.client_capabilities.clone(),
            client_info: Some(self.client_info.clone()),
            log_level: *self.log_level.lock().expect("legacy log level lock"),
        }
    }

    /// Record the level of a `logging/setLevel` request.
    pub fn set_log_level(&self, level: LoggingLevel) {
        *self.log_level.lock().expect("legacy log level lock") = Some(level);
    }

    /// Return whether a log message of `level` passes the level that the
    /// client set. Without a level, every message passes.
    pub fn admits_log(&self, level: LoggingLevel) -> bool {
        self.log_level
            .lock()
            .expect("legacy log level lock")
            .is_none_or(|minimum| level >= minimum)
    }
}

/// The era routing of one request.
#[derive(Debug)]
pub enum Routed {
    /// The legacy `initialize` handshake.
    Initialize,
    /// A request with its protocol context.
    Request(Box<RequestContext>),
}

/// Methods that exist only in the modern era. The task methods belong to
/// the Tasks extension, which is modern only.
fn modern_only_method(method: &str) -> bool {
    matches!(
        method,
        "server/discover" | "subscriptions/listen" | "tasks/get" | "tasks/update" | "tasks/cancel"
    )
}

/// Route one request of a connection.
///
/// A request whose `_meta` names a protocol version is modern: the version
/// must be a modern version that the server supports, and the request must
/// declare its client capabilities. Any other request is legacy: `initialize`
/// starts the handshake, and the rest need it first.
///
/// # Errors
///
/// Returns the error that answers a request that cannot be served.
pub fn route(
    request: &JSONRPCRequest,
    legacy: Option<&LegacySession>,
    versions: &SupportedProtocolVersions,
) -> Result<Routed> {
    let method = request.request.method.as_str();
    // A server without modern versions is a legacy server: like a server of
    // 2025-11-25, it ignores the modern `_meta` and knows no modern method,
    // so a probing client falls back to `initialize`.
    let modern = versions.supports_era(Era::Modern);
    let meta = request
        .request
        .params
        .as_ref()
        .and_then(|params| params._meta.as_ref())
        .filter(|_| modern);
    if let Some(version) = meta.and_then(|meta| meta.protocol_version.as_ref())
        && (version.era() != Era::Modern || !versions.contains(version))
    {
        return Err(unsupported_version(versions, version.as_str()));
    }
    if let Some(context) = meta.and_then(RequestContext::from_meta) {
        if is_legacy_method(method) {
            return Err(Error::MethodNotFound(method.to_owned()));
        }
        return Ok(Routed::Request(Box::new(context?)));
    }
    if method == "initialize" {
        return Ok(Routed::Initialize);
    }
    if modern_only_method(method) && (legacy.is_some() || !modern) {
        return Err(Error::MethodNotFound(method.to_owned()));
    }
    let Some(session) = legacy else {
        return Err(Error::InvalidParams(
            "the request has no io.modelcontextprotocol/protocolVersion in _meta, and the \
             connection has no initialize handshake"
                .to_owned(),
        ));
    };
    Ok(Routed::Request(Box::new(session.request_context())))
}

/// Return the error for a request of an unsupported version, naming the
/// versions that the server supports.
pub fn unsupported_version(versions: &SupportedProtocolVersions, requested: &str) -> Error {
    Error::UnsupportedProtocolVersion {
        supported: versions
            .as_slice()
            .iter()
            .map(|version| version.as_str().to_owned())
            .collect(),
        requested: requested.to_owned(),
    }
}

/// Negotiate the legacy version of an `initialize` request: the requested
/// version when the server supports it, and else the newest legacy version.
///
/// # Errors
///
/// Returns an unsupported-version error, naming the supported versions, when
/// the server has no legacy version.
pub fn negotiate_legacy(
    requested: &ProtocolVersion,
    versions: &SupportedProtocolVersions,
) -> Result<ProtocolVersion> {
    let Some(legacy) = versions.of_era(Era::Legacy) else {
        return Err(unsupported_version(versions, requested.as_str()));
    };
    if requested.era() == Era::Legacy && legacy.contains(requested) {
        Ok(requested.clone())
    } else {
        Ok(legacy.preferred().clone())
    }
}

/// Return the methods whose result may be an input-required result.
pub fn accepts_input_required(method: &str) -> bool {
    matches!(method, "tools/call" | "prompts/get" | "resources/read")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schema::{JSONRPCMessage, JSONRPCRequest};

    fn request(value: serde_json::Value) -> JSONRPCRequest {
        match serde_json::from_value(value).unwrap() {
            JSONRPCMessage::Request(request) => request,
            other => panic!("not a request: {other:?}"),
        }
    }

    fn modern(method: &str, version: &str) -> JSONRPCRequest {
        request(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": {"_meta": {
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": {}
            }}
        }))
    }

    #[test]
    fn modern_requests_route_with_their_context() {
        let routed = route(
            &modern("tools/list", "2026-07-28"),
            None,
            &SupportedProtocolVersions::default(),
        )
        .unwrap();
        let Routed::Request(context) = routed else {
            panic!("not a request")
        };
        assert_eq!(context.era(), Era::Modern);
    }

    #[test]
    fn unsupported_and_legacy_versions_in_meta_are_refused() {
        for version in ["2027-01-01", "2025-11-25"] {
            let error = route(
                &modern("tools/list", version),
                None,
                &SupportedProtocolVersions::default(),
            )
            .unwrap_err();
            let Error::UnsupportedProtocolVersion {
                supported,
                requested,
            } = error
            else {
                panic!("wrong error: {error:?}")
            };
            assert_eq!(requested, version);
            assert_eq!(supported, ["2026-07-28", "2025-11-25", "2025-06-18"]);
        }
    }

    #[test]
    fn modern_requests_need_capabilities_and_modern_methods() {
        let missing = request(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
            "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}
        }));
        assert!(matches!(
            route(&missing, None, &SupportedProtocolVersions::default()),
            Err(Error::InvalidParams(_))
        ));
        assert!(matches!(
            route(
                &modern("ping", "2026-07-28"),
                None,
                &SupportedProtocolVersions::default()
            ),
            Err(Error::MethodNotFound(_))
        ));
    }

    #[test]
    fn unmarked_requests_need_a_handshake() {
        let unmarked = request(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        assert!(matches!(
            route(&unmarked, None, &SupportedProtocolVersions::default()),
            Err(Error::InvalidParams(_))
        ));
        let session = LegacySession {
            protocol_version: ProtocolVersion::V2025_11_25,
            client_capabilities: ClientCapabilities::default(),
            client_info: Implementation::new("c", "1"),
            server_capabilities: ServerCapabilities::default(),
            log_level: Mutex::new(None),
        };
        assert!(matches!(
            route(
                &unmarked,
                Some(&session),
                &SupportedProtocolVersions::default()
            ),
            Ok(Routed::Request(_))
        ));
        let discover = request(json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover"}));
        assert!(matches!(
            route(
                &discover,
                Some(&session),
                &SupportedProtocolVersions::default()
            ),
            Err(Error::MethodNotFound(_))
        ));
    }

    #[test]
    fn legacy_negotiation_falls_back_to_the_newest_legacy_version() {
        assert_eq!(
            negotiate_legacy(
                &ProtocolVersion::V2025_11_25,
                &SupportedProtocolVersions::default()
            )
            .unwrap(),
            ProtocolVersion::V2025_11_25
        );
        assert_eq!(
            negotiate_legacy(
                &ProtocolVersion::V2026_07_28,
                &SupportedProtocolVersions::default()
            )
            .unwrap(),
            ProtocolVersion::V2025_11_25
        );
        assert!(
            negotiate_legacy(
                &ProtocolVersion::V2025_11_25,
                &SupportedProtocolVersions::modern_only()
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_log_level_filters_messages() {
        let session = LegacySession {
            protocol_version: ProtocolVersion::V2025_11_25,
            client_capabilities: ClientCapabilities::default(),
            client_info: Implementation::new("c", "1"),
            server_capabilities: ServerCapabilities::default(),
            log_level: Mutex::new(None),
        };
        assert!(session.admits_log(LoggingLevel::Debug));
        session.set_log_level(LoggingLevel::Warning);
        assert!(!session.admits_log(LoggingLevel::Info));
        assert!(session.admits_log(LoggingLevel::Error));
    }
}
