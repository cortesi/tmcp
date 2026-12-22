use std::{io, result::Result as StdResult};

use serde_json::Value;
use thiserror::Error;

use crate::schema::{CallToolResult, ClientCapabilities, InputRequiredResult, MalformedMessage};

#[derive(Error, Debug, Clone)]
/// Error type for MCP operations.
#[non_exhaustive]
pub enum Error {
    /// I/O error with a message.
    #[error("IO error: {message}")]
    Io {
        /// Error message details.
        message: String,
    },

    /// JSON serialization or parsing error.
    #[error("JSON serialization error: {message}")]
    JsonParse {
        /// Error message details.
        message: String,
    },

    /// Transport-layer error.
    #[error("Transport error: {0}")]
    Transport(String),

    /// Protocol-level error.
    #[error("Protocol error: {0}")]
    Protocol(String),

    /// Invalid request error.
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    /// Method not found error.
    #[error("Method not found: {0}")]
    MethodNotFound(String),

    /// Invalid parameters error.
    #[error("Invalid parameters: {0}")]
    InvalidParams(String),

    /// Internal error.
    #[error("Internal error: {0}")]
    InternalError(String),

    /// The connection to the peer is closed or was lost.
    #[error("Connection closed")]
    ConnectionClosed,

    /// Resource not found error.
    #[error("Resource not found: {uri}")]
    ResourceNotFound {
        /// Missing resource URI.
        uri: String,
    },

    /// Tool execution failed error.
    #[error("Tool execution failed for '{tool}': {message}")]
    ToolExecutionFailed {
        /// Tool name that failed.
        tool: String,
        /// Error message details.
        message: String,
    },

    /// Invalid message format error.
    #[error("Invalid message format: {message}")]
    InvalidMessageFormat {
        /// Error message details.
        message: String,
    },

    /// The peer sent something that is not a JSON-RPC message. A transport
    /// stream reports it and goes on with the next message.
    #[error("Malformed message: {0}")]
    MalformedMessage(MalformedMessage),

    /// Tool not found error.
    #[error("Tool not found: {0}")]
    ToolNotFound(String),

    /// Prompt not found error.
    #[error("Prompt not found: {0}")]
    PromptNotFound(String),

    /// Tool group not found error.
    #[error("Tool group not found: {0}")]
    GroupNotFound(String),

    /// Tool group requires its parent to be active.
    #[error("Tool group '{group}' requires active parent '{parent}'")]
    GroupInactive {
        /// Child group name.
        group: String,
        /// Parent group name.
        parent: String,
    },

    /// Invalid configuration error.
    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(String),

    /// The peer, or an authorization server, refused the authorization.
    ///
    /// The HTTP client returns it for a 401, and for a 403 with a Bearer
    /// challenge.
    #[error("Authorization failed: {message}")]
    AuthorizationFailed {
        /// Error message details.
        message: String,
        /// The Bearer challenge of the server, when it sent one.
        challenge: Option<Box<AuthChallenge>>,
    },

    /// Request timed out.
    #[error(
        "Request timed out after {timeout_ms}ms{}",
        .request_id.as_ref().map(|id| format!(": {id}")).unwrap_or_default()
    )]
    Timeout {
        /// The request ID that timed out, if the request had one.
        request_id: Option<String>,
        /// Timeout duration in milliseconds.
        timeout_ms: u64,
    },

    /// Request was cancelled.
    #[error("Request cancelled: {request_id}")]
    Cancelled {
        /// The request ID that was cancelled.
        request_id: String,
    },

    /// A custom request or its result is larger than its payload limit.
    #[error("Payload of {method} is {size} bytes, over the limit of {limit} bytes")]
    PayloadTooLarge {
        /// The method of the request.
        method: String,
        /// The size of the JSON encoding of the payload, in bytes.
        size: usize,
        /// The payload limit, in bytes.
        limit: usize,
    },

    /// The server does not support the protocol version of the request.
    #[error("Unsupported protocol version {requested}; the server supports {supported:?}")]
    UnsupportedProtocolVersion {
        /// The versions that the server supports.
        supported: Vec<String>,
        /// The version that the request named.
        requested: String,
    },

    /// The request needs client capabilities that it did not declare.
    #[error("The request needs client capabilities that it did not declare")]
    MissingClientCapability(Box<ClientCapabilities>),

    /// The HTTP headers of a request do not match its body, or a required
    /// header is missing or malformed.
    #[error("Header mismatch: {0}")]
    HeaderMismatch(String),

    /// The operation exists only in the legacy era, and the request or the
    /// connection is modern.
    #[error("{0} needs a legacy MCP connection")]
    RequiresLegacy(String),

    /// A handler asked for client input where the protocol does not allow it.
    #[error(
        "{method} is not possible here: only the handlers of tools/call, prompts/get, and \
         resources/read can ask for client input"
    )]
    InputNotAllowed {
        /// The method of the refused ask, such as `elicitation/create`, or
        /// the method whose handler returned an input-required result.
        method: String,
    },

    /// The input that a client sent back is not usable: an answer or the state
    /// does not decode, or the state was changed, has expired, or was used.
    #[error("Client input rejected: {0}")]
    InputRejected(String),

    /// The handler needs client input before it can finish. The framework
    /// answers the request with this input-required result.
    #[error("The request needs client input")]
    InputRequired(Box<InputRequiredResult>),
}

impl From<InputRequiredResult> for Error {
    /// Ask for client input: a handler returns the input-required result
    /// with `?` or `Err(result.into())`.
    fn from(result: InputRequiredResult) -> Self {
        Self::InputRequired(Box::new(result))
    }
}

/// The error of a tool that returns [`ToolResult`]. The model sees it as a
/// tool result with `isError`.
///
/// `?` converts an [`enum@Error`] or an [`InputRequiredResult`] into it. A
/// failure becomes a tool error. An outcome that the protocol defines for the
/// request stays that outcome: an input-required result, a missing client
/// capability, a rejected input state, or a cancellation.
#[derive(Debug, Clone, Error)]
#[error("{code}: {message}")]
pub struct ToolError {
    /// Error code identifier for the tool failure.
    pub code: &'static str,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured payload to return with the error.
    pub structured: Option<Value>,
    /// The error that answers the request in place of a tool result.
    protocol: Option<Box<Error>>,
}

/// Standard error code for invalid input parameters.
pub const TOOL_ERROR_INVALID_INPUT: &str = "INVALID_INPUT";
/// Standard error code for resource not found.
pub const TOOL_ERROR_NOT_FOUND: &str = "NOT_FOUND";
/// Standard error code for operation timeout.
pub const TOOL_ERROR_TIMEOUT: &str = "TIMEOUT";
/// Standard error code for internal errors.
pub const TOOL_ERROR_INTERNAL: &str = "INTERNAL";

impl ToolError {
    /// Build a new tool error with a code and message.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            structured: None,
            protocol: None,
        }
    }

    /// Attach structured content to the tool error.
    pub fn with_structured(mut self, structured: Value) -> Self {
        self.structured = Some(structured);
        self
    }

    /// Create an invalid input error for validation failures.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(TOOL_ERROR_INVALID_INPUT, message)
    }

    /// Create a not found error when a resource or target cannot be located.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(TOOL_ERROR_NOT_FOUND, message)
    }

    /// Create a timeout error when an operation exceeds its time limit.
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(TOOL_ERROR_TIMEOUT, message)
    }

    /// Create an internal error for unexpected failures.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(TOOL_ERROR_INTERNAL, message)
    }
}

impl From<Error> for ToolError {
    fn from(error: Error) -> Self {
        let message = error.to_string();
        match error {
            Error::InvalidParams(message) => Self::invalid_input(message),
            Error::ResourceNotFound { .. } => Self::not_found(message),
            Error::Timeout { .. } => Self::timeout(message),
            Error::InputRequired(_)
            | Error::MissingClientCapability(_)
            | Error::InputRejected(_)
            | Error::Cancelled { .. } => Self {
                protocol: Some(Box::new(error)),
                ..Self::internal(message)
            },
            _ => Self::internal(message),
        }
    }
}

impl From<InputRequiredResult> for ToolError {
    /// Ask for client input: a tool returns the input-required result with
    /// `Err(result.into())`.
    fn from(result: InputRequiredResult) -> Self {
        Error::from(result).into()
    }
}

impl TryFrom<ToolError> for CallToolResult {
    type Error = Error;

    /// Return the tool result of the error, or the protocol error that
    /// answers the request in its place.
    fn try_from(error: ToolError) -> Result<Self> {
        if let Some(protocol) = error.protocol {
            return Err(*protocol);
        }
        let mut result = Self::error(error.code, error.message);
        if let Some(structured) = error.structured {
            result = result.with_structured_content(structured);
        }
        Ok(result)
    }
}

/// The Bearer challenge of a `WWW-Authenticate` header, which says what
/// authorization a refused request needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthChallenge {
    /// The error code, such as `invalid_token` or `insufficient_scope`.
    pub error: Option<String>,
    /// The scopes that the request needs.
    pub scopes: Vec<String>,
    /// The URL of the protected resource metadata of the server.
    pub resource_metadata: Option<String>,
}

impl Error {
    /// Create an [`Error::AuthorizationFailed`] without a challenge.
    pub fn authorization_failed(message: impl Into<String>) -> Self {
        Self::AuthorizationFailed {
            message: message.into(),
            challenge: None,
        }
    }

    /// Create a ToolExecutionFailed error
    pub fn tool_execution_failed(tool: impl Into<String>, message: impl Into<String>) -> Self {
        Self::ToolExecutionFailed {
            tool: tool.into(),
            message: message.into(),
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io {
            message: err.to_string(),
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Self::JsonParse {
            message: err.to_string(),
        }
    }
}

/// Result alias using the crate error type.
pub type Result<T> = StdResult<T, Error>;

/// Result alias for tool calls that return structured tool errors.
pub type ToolResult<T = CallToolResult> = StdResult<T, ToolError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_become_tool_errors() {
        for (error, code) in [
            (
                Error::InvalidParams("bad".to_owned()),
                TOOL_ERROR_INVALID_INPUT,
            ),
            (
                Error::ResourceNotFound {
                    uri: "file:///a".to_owned(),
                },
                TOOL_ERROR_NOT_FOUND,
            ),
            (
                Error::Timeout {
                    request_id: Some("1".to_owned()),
                    timeout_ms: 5,
                },
                TOOL_ERROR_TIMEOUT,
            ),
            (Error::Transport("down".to_owned()), TOOL_ERROR_INTERNAL),
        ] {
            let result = CallToolResult::try_from(ToolError::from(error)).expect("a tool result");
            assert!(result.is_error());
            assert_eq!(result.structured_content.expect("structured")["code"], code);
        }
    }

    #[test]
    fn protocol_outcomes_survive_the_tool_error() {
        let input = InputRequiredResult::new()
            .with_state(&"step")
            .expect("state");
        let outcome = CallToolResult::try_from(ToolError::from(input));
        assert!(
            matches!(&outcome, Err(Error::InputRequired(input)) if input.request_state.is_some()),
            "{outcome:?}"
        );
        for error in [
            Error::MissingClientCapability(Box::default()),
            Error::InputRejected("used".to_owned()),
            Error::Cancelled {
                request_id: "1".to_owned(),
            },
        ] {
            let text = error.to_string();
            let outcome = CallToolResult::try_from(ToolError::from(error));
            assert_eq!(outcome.expect_err("a protocol error").to_string(), text);
        }
    }
}
