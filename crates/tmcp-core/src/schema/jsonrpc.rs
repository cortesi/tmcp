use std::{
    borrow::Cow,
    collections::HashSet,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};
use thiserror::Error;

use super::{ClientCapabilities, Era, Implementation, LoggingLevel};
use crate::macros::with_meta;

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";

/// A released MCP protocol version in `YYYY-MM-DD` form.
///
/// Versions order by date, so a later revision compares greater.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ProtocolVersion(Cow<'static, str>);

impl ProtocolVersion {
    /// MCP revision 2026-07-28, the first of the modern era.
    pub const V2026_07_28: Self = Self(Cow::Borrowed("2026-07-28"));
    /// MCP revision 2025-11-25, the last of the legacy era.
    pub const V2025_11_25: Self = Self(Cow::Borrowed("2025-11-25"));
    /// MCP revision 2025-06-18, a legacy revision.
    pub const V2025_06_18: Self = Self(Cow::Borrowed("2025-06-18"));
    /// MCP revision 2025-03-26, a legacy revision.
    pub const V2025_03_26: Self = Self(Cow::Borrowed("2025-03-26"));

    /// Return the protocol version string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the era of this version: modern from 2026-07-28 on, and legacy
    /// before.
    pub fn era(&self) -> Era {
        if *self >= Self::V2026_07_28 {
            Era::Modern
        } else {
            Era::Legacy
        }
    }
}

impl Display for ProtocolVersion {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for ProtocolVersion {
    type Err = ProtocolVersionError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if valid_release_date(value) {
            Ok(Self(Cow::Owned(value.to_owned())))
        } else {
            Err(ProtocolVersionError {
                value: value.to_owned(),
            })
        }
    }
}

impl<'de> Deserialize<'de> for ProtocolVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// Failure to parse an MCP protocol release date.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("invalid MCP protocol version `{value}`; expected a valid YYYY-MM-DD release date")]
pub struct ProtocolVersionError {
    /// Invalid input value.
    value: String,
}

impl ProtocolVersionError {
    /// Return the invalid input value.
    pub fn value(&self) -> &str {
        &self.value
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

    /// Return the first client-preferred version.
    pub fn preferred(&self) -> &ProtocolVersion {
        &self.versions[0]
    }

    /// Return the server's latest supported version.
    pub fn latest(&self) -> &ProtocolVersion {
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
    /// legacy revision. It rehearses the removal of the legacy era.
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
    fn default() -> Self {
        Self {
            versions: vec![
                ProtocolVersion::V2025_11_25,
                ProtocolVersion::V2025_06_18,
                ProtocolVersion::V2025_03_26,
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

/// Return whether `value` is a valid Gregorian date in `YYYY-MM-DD` form.
fn valid_release_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return false;
    }

    let year = value[..4].parse::<u16>().ok();
    let month = value[5..7].parse::<u8>().ok();
    let day = value[8..].parse::<u8>().ok();
    let (Some(year), Some(month), Some(day)) = (year, month, day) else {
        return false;
    };
    if year == 0 || !(1..=12).contains(&month) {
        return false;
    }

    let days = match month {
        2 if year % 400 == 0 || (year % 4 == 0 && year % 100 != 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=days).contains(&day)
}

/// Refers to any valid JSON-RPC object that can be decoded off the wire, or
/// encoded to be sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JSONRPCMessage {
    /// A request expecting a response.
    Request(JSONRPCRequest),
    /// A notification with no response.
    Notification(JSONRPCNotification),
    /// A response to a request.
    Response(JSONRPCResponse),
}

impl JSONRPCMessage {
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
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProgressToken {
    /// String progress token.
    String(String),
    /// Numeric progress token.
    Number(i64),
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

/// Metadata attached to a request via the reserved `_meta` parameter.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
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
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub protocol_version: Option<ProtocolVersion>,
    /// The client capabilities of a modern request. Required on a modern
    /// request.
    #[serde(
        rename = "io.modelcontextprotocol/clientCapabilities",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_capabilities: Option<Box<ClientCapabilities>>,
    /// The client software of a modern request, self-reported.
    #[serde(
        rename = "io.modelcontextprotocol/clientInfo",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_info: Option<Box<Implementation>>,
    /// The lowest log level that the server may emit for a modern request.
    /// Without it, the server sends no log messages for the request.
    #[serde(
        rename = "io.modelcontextprotocol/logLevel",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub log_level: Option<LoggingLevel>,
    /// Additional metadata fields preserved from the wire.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Decode an optional `_meta` field, and treat a malformed value as absent.
///
/// A malformed protocol field must not fail the decoding of the whole
/// message: the server then answers the request with invalid params, as for a
/// missing field.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: de::DeserializeOwned,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

impl RequestMeta {
    /// Return the W3C `traceparent` of the request, if present.
    pub fn traceparent(&self) -> Option<&str> {
        self.other.get("traceparent").and_then(Value::as_str)
    }

    /// Return the W3C `tracestate` of the request, if present.
    pub fn tracestate(&self) -> Option<&str> {
        self.other.get("tracestate").and_then(Value::as_str)
    }

    /// Return the W3C `baggage` of the request, if present.
    pub fn baggage(&self) -> Option<&str> {
        self.other.get("baggage").and_then(Value::as_str)
    }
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
#[serde(untagged)]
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

/// Legacy MCP error code for a resource that does not exist. Modern servers
/// use [`INVALID_PARAMS`] with the URI in `data`; clients accept both.
pub const RESOURCE_NOT_FOUND: i32 = -32002;

/// Legacy MCP error code (2025-11-25 only) for a request that needs a URL
/// elicitation. Modern servers ask through an input-required result.
pub const URL_ELICITATION_REQUIRED: i32 = -32042;
/// Implementation-defined JSON-RPC error code indicating authorization failed.
/// A client makes it for an HTTP 401; it lies in the range that the
/// specification leaves to implementations (`-32000` to `-32019`).
pub const AUTHORIZATION_FAILED: i32 = -32010;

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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    use super::*;

    #[test]
    fn protocol_version_validates_parse_and_deserialize() {
        let version: ProtocolVersion = "2025-06-18".parse().expect("valid version");
        assert_eq!(version.as_str(), "2025-06-18");
        assert_eq!(serde_json::to_value(&version).unwrap(), "2025-06-18");
        assert_eq!(
            serde_json::from_str::<ProtocolVersion>(r#""2024-02-29""#)
                .unwrap()
                .as_str(),
            "2024-02-29"
        );

        for invalid in ["2025-6-18", "2025-02-29", "0000-01-01", "not-a-date"] {
            let error = invalid.parse::<ProtocolVersion>().unwrap_err();
            assert_eq!(error.value(), invalid);
            assert!(
                serde_json::from_value::<ProtocolVersion>(Value::String(invalid.to_owned()))
                    .is_err()
            );
        }
    }

    #[test]
    fn versions_belong_to_eras_by_date() {
        assert_eq!(ProtocolVersion::V2026_07_28.era(), Era::Modern);
        assert_eq!(ProtocolVersion::V2025_11_25.era(), Era::Legacy);
        let later: ProtocolVersion = "2027-01-01".parse().unwrap();
        assert_eq!(later.era(), Era::Modern);
        assert!(later > ProtocolVersion::V2026_07_28);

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
        let meta: RequestMeta = serde_json::from_value(serde_json::json!({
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
        assert_eq!(meta.other.get("vendor/key"), Some(&serde_json::json!(1)));
        assert_eq!(
            meta.other.get("traceparent").and_then(Value::as_str),
            Some("00-abc-def-01")
        );
    }

    #[test]
    fn malformed_protocol_fields_read_as_absent() {
        let meta: RequestMeta = serde_json::from_value(serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": "not-a-date",
            "io.modelcontextprotocol/clientCapabilities": 7,
            "io.modelcontextprotocol/logLevel": "loud"
        }))
        .unwrap();
        assert!(meta.protocol_version.is_none());
        assert!(meta.client_capabilities.is_none());
        assert!(meta.log_level.is_none());
    }

    #[test]
    fn supported_versions_are_ordered_non_empty_and_unique() {
        let defaults = SupportedProtocolVersions::default();
        assert_eq!(defaults.preferred().as_str(), "2025-11-25");
        assert_eq!(defaults.latest().as_str(), "2025-11-25");
        assert!(defaults.contains(&"2025-03-26".parse().unwrap()));

        assert_eq!(
            SupportedProtocolVersions::new([]).unwrap_err(),
            SupportedProtocolVersionsError::Empty
        );
        let duplicate: ProtocolVersion = "2025-06-18".parse().unwrap();
        assert_eq!(
            SupportedProtocolVersions::new([duplicate.clone(), duplicate.clone()]).unwrap_err(),
            SupportedProtocolVersionsError::Duplicate(duplicate)
        );
    }
}
