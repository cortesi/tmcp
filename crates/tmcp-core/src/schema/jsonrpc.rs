use std::{
    borrow::Cow,
    collections::HashSet,
    fmt::{self, Display, Formatter},
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned},
};
use serde_json::{Map, Value};
use thiserror::Error;

use super::{ClientCapabilities, Era, Implementation, LoggingLevel};
use crate::macros::with_meta;

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";

/// An MCP protocol version, as the wire carries it.
///
/// A released version is a date in `YYYY-MM-DD` form. Any other string is a
/// version that this implementation does not know: a peer can name it, and
/// the negotiation then refuses it by name.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProtocolVersion(Cow<'static, str>);

impl ProtocolVersion {
    /// MCP revision 2026-07-28, the first of the modern era.
    pub const V2026_07_28: Self = Self(Cow::Borrowed("2026-07-28"));
    /// MCP revision 2025-11-25, the last of the legacy era.
    pub const V2025_11_25: Self = Self(Cow::Borrowed("2025-11-25"));
    /// MCP revision 2025-06-18, a legacy revision.
    pub const V2025_06_18: Self = Self(Cow::Borrowed("2025-06-18"));

    /// Return the protocol version string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the era of this version: legacy for a string that sorts before
    /// 2026-07-28, as every earlier release date does, and modern otherwise.
    pub fn era(&self) -> Era {
        if self.as_str() < Self::V2026_07_28.as_str() {
            Era::Legacy
        } else {
            Era::Modern
        }
    }
}

impl Display for ProtocolVersion {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl From<&str> for ProtocolVersion {
    fn from(value: &str) -> Self {
        Self(Cow::Owned(value.to_owned()))
    }
}

/// An ordered, non-empty set of supported MCP protocol versions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SupportedProtocolVersions {
    /// Versions in preference order.
    versions: Vec<ProtocolVersion>,
}

impl SupportedProtocolVersions {
    /// Create a supported-version set in preference order.
    ///
    /// # Errors
    ///
    /// Returns an error if `versions` is empty or contains a duplicate.
    pub fn new(
        versions: impl IntoIterator<Item = ProtocolVersion>,
    ) -> Result<Self, SupportedProtocolVersionsError> {
        let versions: Vec<_> = versions.into_iter().collect();
        if versions.is_empty() {
            return Err(SupportedProtocolVersionsError::Empty);
        }

        let mut unique = HashSet::with_capacity(versions.len());
        for version in &versions {
            if !unique.insert(version) {
                return Err(SupportedProtocolVersionsError::Duplicate(version.clone()));
            }
        }
        Ok(Self { versions })
    }

    /// Return the first version: the one that a client offers first.
    pub fn preferred(&self) -> &ProtocolVersion {
        &self.versions[0]
    }

    /// Return whether this set contains `version`.
    pub fn contains(&self, version: &ProtocolVersion) -> bool {
        self.versions.contains(version)
    }

    /// Return the versions in preference order.
    pub fn as_slice(&self) -> &[ProtocolVersion] {
        &self.versions
    }

    /// Return the versions of `era`, in preference order, or `None` when the
    /// set has none.
    pub fn of_era(&self, era: Era) -> Option<Self> {
        let versions: Vec<_> = self
            .versions
            .iter()
            .filter(|version| version.era() == era)
            .cloned()
            .collect();
        (!versions.is_empty()).then_some(Self { versions })
    }

    /// Return whether the set has a version of `era`.
    pub fn supports_era(&self, era: Era) -> bool {
        self.versions.iter().any(|version| version.era() == era)
    }

    /// The modern versions only: a client or server that never speaks a
    /// legacy revision.
    pub fn modern_only() -> Self {
        Self {
            versions: vec![ProtocolVersion::V2026_07_28],
        }
    }

    /// The legacy versions only: a client or server that keeps the
    /// `initialize` handshake and never speaks a modern revision.
    pub fn legacy_only() -> Self {
        Self {
            versions: vec![ProtocolVersion::V2025_11_25, ProtocolVersion::V2025_06_18],
        }
    }
}

impl Default for SupportedProtocolVersions {
    /// Every version that tmcp speaks, of both eras, with the modern version
    /// preferred.
    fn default() -> Self {
        Self {
            versions: vec![
                ProtocolVersion::V2026_07_28,
                ProtocolVersion::V2025_11_25,
                ProtocolVersion::V2025_06_18,
            ],
        }
    }
}

/// Failure to construct a supported MCP protocol version set.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum SupportedProtocolVersionsError {
    /// The configured version set was empty.
    #[error("supported MCP protocol versions cannot be empty")]
    Empty,
    /// The configured version set contained a duplicate.
    #[error("duplicate supported MCP protocol version `{0}`")]
    Duplicate(ProtocolVersion),
}

/// Refers to any valid JSON-RPC object that can be decoded off the wire, or
/// encoded to be sent.
///
/// An object with a `method` is a request when it has an `id` and a
/// notification when it has none. Any other object is a response.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum JSONRPCMessage {
    /// A request expecting a response.
    Request(JSONRPCRequest),
    /// A notification with no response.
    Notification(JSONRPCNotification),
    /// A response to a request.
    Response(JSONRPCResponse),
}

/// Bytes from a peer that are not a valid JSON-RPC message.
#[derive(Debug, Clone, Error)]
#[error("{reason}")]
pub struct MalformedMessage {
    /// Why the message does not decode.
    pub reason: String,
    /// The error response that answers the message, with its request ID when
    /// that was readable. A malformed notification or response has no answer.
    pub response: Option<Box<JSONRPCErrorResponse>>,
}

impl MalformedMessage {
    /// Refuse a message that expects an answer.
    fn answered(id: Option<RequestId>, code: i32, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            response: Some(Box::new(JSONRPCErrorResponse {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id,
                error: ErrorObject {
                    code,
                    message: reason.clone(),
                    data: None,
                },
            })),
            reason,
        }
    }

    /// Refuse a message that expects no answer.
    fn unanswered(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            response: None,
        }
    }
}

impl<'de> Deserialize<'de> for JSONRPCMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(Value::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl TryFrom<Value> for JSONRPCMessage {
    type Error = MalformedMessage;

    fn try_from(value: Value) -> Result<Self, MalformedMessage> {
        let Value::Object(object) = value else {
            return Err(MalformedMessage::answered(
                None,
                INVALID_REQUEST,
                "a JSON-RPC message must be an object",
            ));
        };
        let has_method = object.contains_key("method");
        if !has_method && (object.contains_key("result") || object.contains_key("error")) {
            return serde_json::from_value(Value::Object(object))
                .map(Self::Response)
                .map_err(|error| {
                    MalformedMessage::unanswered(format!("invalid response: {error}"))
                });
        }
        if object.contains_key("id") || !has_method {
            return decode_request(object).map(Self::Request);
        }
        serde_json::from_value(Value::Object(object))
            .map(Self::Notification)
            .map_err(|error| MalformedMessage::unanswered(format!("invalid notification: {error}")))
    }
}

/// Decode a request, and refuse a malformed one with its ID.
fn decode_request(mut object: Map<String, Value>) -> Result<JSONRPCRequest, MalformedMessage> {
    let id = object
        .remove("id")
        .and_then(|id| serde_json::from_value::<RequestId>(id).ok());
    let refuse = |code, reason: String| MalformedMessage::answered(id.clone(), code, reason);
    let string = |field: &str| match object.get(field) {
        Some(Value::String(value)) => Ok(value.clone()),
        _ => Err(refuse(
            INVALID_REQUEST,
            format!("invalid request: `{field}` must be a string"),
        )),
    };
    let jsonrpc = string("jsonrpc")?;
    if jsonrpc != JSONRPC_VERSION {
        return Err(refuse(
            INVALID_REQUEST,
            format!("invalid request: `jsonrpc` must be \"{JSONRPC_VERSION}\""),
        ));
    }
    let method = string("method")?;
    let params = object
        .get("params")
        .map(Option::<RequestParams>::deserialize)
        .transpose()
        .map_err(|error| refuse(INVALID_PARAMS, format!("invalid params: {error}")))?
        .flatten();
    let Some(id) = id.clone() else {
        return Err(refuse(
            INVALID_REQUEST,
            "invalid request: `id` must be a string or an integer".to_owned(),
        ));
    };
    Ok(JSONRPCRequest {
        jsonrpc,
        id,
        request: Request { method, params },
    })
}

impl JSONRPCMessage {
    /// Decode one message from its JSON text.
    ///
    /// # Errors
    ///
    /// Returns the reason, and the error response to send, when `bytes` is
    /// not JSON or not a JSON-RPC message.
    pub fn from_slice(bytes: &[u8]) -> Result<Self, MalformedMessage> {
        serde_json::from_slice::<Value>(bytes)
            .map_err(|error| {
                MalformedMessage::answered(None, PARSE_ERROR, format!("parse error: {error}"))
            })?
            .try_into()
    }

    /// Returns the metadata of the message for a transport log: its kind,
    /// ID, method, and error code. It never shows a payload.
    pub fn summary(&self) -> MessageSummary<'_> {
        MessageSummary(self)
    }
}

/// The longest method name or request ID that a transport log shows.
const SUMMARY_FIELD_CHARS: usize = 64;

/// The metadata of one message for a transport log.
pub struct MessageSummary<'a>(&'a JSONRPCMessage);

impl Display for MessageSummary<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            JSONRPCMessage::Request(request) => write!(
                f,
                "request {} {}",
                BoundedId(&request.id),
                Bounded(&request.request.method)
            ),
            JSONRPCMessage::Notification(notification) => write!(
                f,
                "notification {}",
                Bounded(&notification.notification.method)
            ),
            JSONRPCMessage::Response(JSONRPCResponse::Result(response)) => {
                write!(f, "response {}", BoundedId(&response.id))
            }
            JSONRPCMessage::Response(JSONRPCResponse::Error(response)) => match &response.id {
                Some(id) => write!(
                    f,
                    "error response {} code {}",
                    BoundedId(id),
                    response.error.code
                ),
                None => write!(f, "error response code {}", response.error.code),
            },
        }
    }
}

/// A peer-supplied string, cut at `SUMMARY_FIELD_CHARS` characters.
struct Bounded<'a>(&'a str);

impl Display for Bounded<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0.char_indices().nth(SUMMARY_FIELD_CHARS) {
            Some((end, _)) => write!(f, "{:?}...", &self.0[..end]),
            None => write!(f, "{:?}", self.0),
        }
    }
}

/// A request ID: a number as it is, and a string through `Bounded`.
struct BoundedId<'a>(&'a RequestId);

impl Display for BoundedId<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            RequestId::Number(number) => write!(f, "{number}"),
            RequestId::String(text) => Bounded(text).fmt(f),
        }
    }
}

/// A progress token, used to associate progress notifications with the original
/// request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged, expecting = "expected a string or an integer")]
pub enum ProgressToken {
    /// String progress token.
    String(String),
    /// Numeric progress token.
    Number(i64),
}

impl From<&str> for ProgressToken {
    fn from(token: &str) -> Self {
        Self::String(token.to_owned())
    }
}

impl From<String> for ProgressToken {
    fn from(token: String) -> Self {
        Self::String(token)
    }
}

impl From<i64> for ProgressToken {
    fn from(token: i64) -> Self {
        Self::Number(token)
    }
}

/// An opaque token used to represent a cursor for pagination.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct Cursor(pub String);

impl From<&str> for Cursor {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for Cursor {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&String> for Cursor {
    fn from(s: &String) -> Self {
        Self(s.clone())
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Common params for any request.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RequestParams {
    /// Request metadata reserved by the protocol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _meta: Option<RequestMeta>,
    /// Method-specific parameters.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// The `_meta` key of the protocol version of a modern request.
const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// The `_meta` key of the client capabilities of a modern request.
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
/// The `_meta` key of the client software of a modern request.
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
/// The `_meta` key of the log level of a modern request.
const META_LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";

/// Metadata attached to a request via the reserved `_meta` parameter.
///
/// A field of the wrong type does not decode, and the error names it.
#[derive(Debug, Clone, Serialize, Default)]
pub struct RequestMeta {
    /// If specified, the caller is requesting out-of-band progress
    /// notifications for this request (as represented by
    /// notifications/progress). The value of this parameter is an opaque token
    /// that will be attached to any subsequent notifications. The receiver is
    /// not obligated to provide these notifications.
    #[serde(rename = "progressToken", skip_serializing_if = "Option::is_none")]
    pub progress_token: Option<ProgressToken>,
    /// The protocol version of a modern request. Its presence marks the
    /// request as modern.
    #[serde(
        rename = "io.modelcontextprotocol/protocolVersion",
        skip_serializing_if = "Option::is_none"
    )]
    pub protocol_version: Option<ProtocolVersion>,
    /// The client capabilities of a modern request. Required on a modern
    /// request.
    #[serde(
        rename = "io.modelcontextprotocol/clientCapabilities",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_capabilities: Option<Box<ClientCapabilities>>,
    /// The client software of a modern request, self-reported.
    #[serde(
        rename = "io.modelcontextprotocol/clientInfo",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_info: Option<Box<Implementation>>,
    /// The lowest log level that the server may emit for a modern request.
    /// Without it, the server sends no log messages for the request.
    #[serde(
        rename = "io.modelcontextprotocol/logLevel",
        skip_serializing_if = "Option::is_none"
    )]
    pub log_level: Option<LoggingLevel>,
    /// Additional metadata fields preserved from the wire.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl<'de> Deserialize<'de> for RequestMeta {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut other = Map::deserialize(deserializer)?;
        Ok(Self {
            progress_token: take(&mut other, "progressToken")?,
            protocol_version: take(&mut other, META_PROTOCOL_VERSION)?,
            client_capabilities: take(&mut other, META_CLIENT_CAPABILITIES)?,
            client_info: take(&mut other, META_CLIENT_INFO)?,
            log_level: take(&mut other, META_LOG_LEVEL)?,
            other,
        })
    }
}

/// Take the field `key` out of a request `_meta`, or return `None` when it is
/// absent. The error of a malformed field names it.
fn take<T: DeserializeOwned, E: de::Error>(
    meta: &mut Map<String, Value>,
    key: &str,
) -> Result<Option<T>, E> {
    meta.remove(key)
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| E::custom(format!("`_meta` field `{key}`: {error}")))
}

/// The method and params of a JSON-RPC request, without the envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    /// The method being invoked.
    pub method: String,
    /// Parameters for the method, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<RequestParams>,
}

/// Common params for any notification.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NotificationParams {
    /// This parameter name is reserved by MCP to allow clients and servers to
    /// attach additional metadata to their notifications.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _meta: Option<Map<String, Value>>,
    /// Method-specific parameters.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// The method and params of a JSON-RPC notification, without the envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    /// The notification method.
    pub method: String,
    /// Parameters for the notification, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<NotificationParams>,
}

/// The payload of a successful JSON-RPC response.
#[with_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JSONRPCResult {
    /// This result property is reserved by the protocol to allow clients and
    /// servers to attach additional metadata to their responses.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A uniquely identifying ID for a request in JSON-RPC.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(untagged, expecting = "expected a string or an integer")]
pub enum RequestId {
    /// String request ID.
    String(String),
    /// Numeric request ID.
    Number(i64),
}

impl Display for RequestId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(s) => write!(f, "{s}"),
            Self::Number(n) => write!(f, "{n}"),
        }
    }
}

/// A request that expects a response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JSONRPCRequest {
    /// JSON-RPC protocol version, always "2.0".
    pub jsonrpc: String,
    /// Identifier correlating the request with its response.
    pub id: RequestId,
    /// The method and params of the request.
    #[serde(flatten)]
    pub request: Request,
}

/// A notification which does not expect a response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JSONRPCNotification {
    /// JSON-RPC protocol version, always "2.0".
    pub jsonrpc: String,
    /// The method and params of the notification.
    #[serde(flatten)]
    pub notification: Notification,
}

/// A successful (non-error) response to a request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JSONRPCResultResponse {
    /// JSON-RPC protocol version, always "2.0".
    pub jsonrpc: String,
    /// Identifier of the request this responds to.
    pub id: RequestId,
    /// The result payload.
    pub result: JSONRPCResult,
}

/// A response to a request that indicates an error occurred.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JSONRPCErrorResponse {
    /// JSON-RPC protocol version, always "2.0".
    pub jsonrpc: String,
    /// Identifier of the request this responds to, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    /// Details of the error.
    pub error: ErrorObject,
}

/// A response to a request, containing either the result or error.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JSONRPCResponse {
    /// A successful response.
    Result(JSONRPCResultResponse),
    /// An error response.
    Error(JSONRPCErrorResponse),
}

// Standard JSON-RPC error codes
/// JSON-RPC parse error code.
pub const PARSE_ERROR: i32 = -32700;
/// JSON-RPC invalid request error code.
pub const INVALID_REQUEST: i32 = -32600;
/// JSON-RPC method not found error code.
pub const METHOD_NOT_FOUND: i32 = -32601;
/// JSON-RPC invalid params error code.
pub const INVALID_PARAMS: i32 = -32602;
/// JSON-RPC internal error code.
pub const INTERNAL_ERROR: i32 = -32603;

/// MCP error code: the HTTP headers of a request do not match its body, or a
/// required header is missing or malformed.
pub const HEADER_MISMATCH: i32 = -32020;
/// MCP error code: the request needs a client capability that it did not
/// declare.
pub const MISSING_REQUIRED_CLIENT_CAPABILITY: i32 = -32021;
/// MCP error code: the server does not support the protocol version of the
/// request.
pub const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

/// The `data` of an unsupported-protocol-version error.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnsupportedProtocolVersionData {
    /// The versions that the server supports.
    pub supported: Vec<String>,
    /// The version that the request named.
    pub requested: String,
}

/// The `data` of a missing-required-client-capability error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissingClientCapabilityData {
    /// The capabilities that the request needs.
    #[serde(rename = "requiredCapabilities")]
    pub required_capabilities: ClientCapabilities,
}

/// The error payload of a JSON-RPC error response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorObject {
    /// The error type that occurred.
    pub code: i32,
    /// A short description of the error. The message SHOULD be limited to a
    /// concise single sentence.
    pub message: String,
    /// Additional information about the error. The value of this member is
    /// defined by the sender (e.g. detailed error information, nested
    /// errors etc.).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// A response that indicates success but carries no data.
pub type EmptyResult = JSONRPCResult;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_protocol_version_holds_any_string() {
        for version in ["2025-06-18", "v999.0.0", "DRAFT-2027-v1"] {
            let decoded: ProtocolVersion = serde_json::from_value(json!(version)).unwrap();
            assert_eq!(decoded, ProtocolVersion::from(version));
            assert_eq!(serde_json::to_value(&decoded).unwrap(), version);
        }
        assert!(serde_json::from_value::<ProtocolVersion>(json!(20260728)).is_err());
    }

    #[test]
    fn versions_belong_to_eras_by_date() {
        assert_eq!(ProtocolVersion::V2026_07_28.era(), Era::Modern);
        assert_eq!(ProtocolVersion::V2025_11_25.era(), Era::Legacy);
        assert_eq!(ProtocolVersion::from("2027-01-01").era(), Era::Modern);

        let dual = SupportedProtocolVersions::new([
            ProtocolVersion::V2026_07_28,
            ProtocolVersion::V2025_11_25,
        ])
        .unwrap();
        assert!(dual.supports_era(Era::Modern) && dual.supports_era(Era::Legacy));
        assert_eq!(
            dual.of_era(Era::Legacy).unwrap().as_slice(),
            &[ProtocolVersion::V2025_11_25]
        );
        assert!(
            SupportedProtocolVersions::modern_only()
                .of_era(Era::Legacy)
                .is_none()
        );
        assert!(!SupportedProtocolVersions::legacy_only().supports_era(Era::Modern));
    }

    #[test]
    fn request_meta_reads_modern_fields() {
        let meta: RequestMeta = serde_json::from_value(json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {"elicitation": {}},
            "io.modelcontextprotocol/clientInfo": {"name": "c", "version": "1"},
            "io.modelcontextprotocol/logLevel": "info",
            "traceparent": "00-abc-def-01",
            "vendor/key": 1
        }))
        .unwrap();
        assert_eq!(meta.protocol_version, Some(ProtocolVersion::V2026_07_28));
        assert!(meta.client_capabilities.unwrap().elicitation.is_some());
        assert_eq!(meta.client_info.unwrap().name, "c");
        assert_eq!(meta.log_level, Some(LoggingLevel::Info));
        assert_eq!(meta.other.get("vendor/key"), Some(&json!(1)));
        assert_eq!(
            meta.other.get("traceparent").and_then(Value::as_str),
            Some("00-abc-def-01")
        );
    }

    #[test]
    fn a_malformed_protocol_field_fails_by_name() {
        for (key, value) in [
            ("progressToken", json!(1.5)),
            (META_PROTOCOL_VERSION, json!(7)),
            (META_PROTOCOL_VERSION, Value::Null),
            (META_CLIENT_CAPABILITIES, json!(7)),
            (META_CLIENT_INFO, json!("client")),
            (META_LOG_LEVEL, json!("loud")),
        ] {
            let error = serde_json::from_value::<RequestMeta>(json!({key: value})).unwrap_err();
            assert!(error.to_string().contains(key), "{error}");
        }
        let meta: RequestMeta =
            serde_json::from_value(json!({META_PROTOCOL_VERSION: "v999.0.0"})).unwrap();
        assert_eq!(meta.protocol_version.unwrap().as_str(), "v999.0.0");
    }

    #[test]
    fn supported_versions_are_ordered_non_empty_and_unique() {
        assert_eq!(
            SupportedProtocolVersions::default().as_slice(),
            &[
                ProtocolVersion::V2026_07_28,
                ProtocolVersion::V2025_11_25,
                ProtocolVersion::V2025_06_18,
            ]
        );
        assert_eq!(
            SupportedProtocolVersions::default().preferred(),
            &ProtocolVersion::V2026_07_28
        );

        assert_eq!(
            SupportedProtocolVersions::new([]).unwrap_err(),
            SupportedProtocolVersionsError::Empty
        );
        let duplicate = ProtocolVersion::V2025_06_18;
        assert_eq!(
            SupportedProtocolVersions::new([duplicate.clone(), duplicate.clone()]).unwrap_err(),
            SupportedProtocolVersionsError::Duplicate(duplicate)
        );
    }

    #[test]
    fn a_malformed_request_is_refused_with_its_id() {
        for (message, id, code) in [
            (
                json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list",
                    "params": {"_meta": {"progressToken": 1.5}}}),
                Some(RequestId::Number(7)),
                INVALID_PARAMS,
            ),
            (
                json!({"jsonrpc": "2.0", "id": "a", "method": "tools/list", "params": []}),
                Some(RequestId::String("a".to_owned())),
                INVALID_PARAMS,
            ),
            (
                json!({"jsonrpc": "2.0", "id": 7, "method": 5}),
                Some(RequestId::Number(7)),
                INVALID_REQUEST,
            ),
            (
                json!({"jsonrpc": "1.0", "id": 7, "method": "ping"}),
                Some(RequestId::Number(7)),
                INVALID_REQUEST,
            ),
            (
                json!({"id": 7, "method": "ping"}),
                Some(RequestId::Number(7)),
                INVALID_REQUEST,
            ),
            (
                json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
                None,
                INVALID_REQUEST,
            ),
            (
                json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
                None,
                INVALID_REQUEST,
            ),
            (json!([]), None, INVALID_REQUEST),
        ] {
            let error = JSONRPCMessage::try_from(message.clone()).unwrap_err();
            let response = error.response.expect("a request has an answer");
            assert_eq!(response.id, id, "{message}");
            assert_eq!(response.error.code, code, "{message}");
        }
        let error = JSONRPCMessage::from_slice(b"{\"jsonrpc\"").unwrap_err();
        assert_eq!(error.response.unwrap().error.code, PARSE_ERROR);
    }

    #[test]
    fn a_malformed_notification_or_response_has_no_answer() {
        for message in [
            json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": 5}),
            json!({"jsonrpc": "2.0", "id": 1, "result": 5}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {}}),
        ] {
            let error = JSONRPCMessage::try_from(message.clone()).unwrap_err();
            assert!(error.response.is_none(), "{message}");
        }
    }
}
