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

    /// Authorization failed error.
    #[error("Authorization failed: {0}")]
    AuthorizationFailed(String),

    /// Request timed out.
    #[error("Request timed out after {timeout_ms}ms: {request_id}")]
    Timeout {
        /// The request ID that timed out.
        request_id: String,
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

    /// The state of an input-required retry is invalid, expired, or used.
    #[error("Input state rejected: {0}")]
    InputExpired(String),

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

#[derive(Debug, Clone, Error)]
/// Error type for tool calls that should be surfaced as tool results.
///
/// An [`Error`] converts into it with `?` and keeps its meaning: the call is
/// then answered with that protocol outcome, not with a tool result. This is
/// how a tool returns an [`InputRequiredResult`].
#[error("{code}: {message}")]
pub struct ToolError {
    /// Error code identifier for the tool failure.
    pub code: &'static str,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured payload to return with the error.
    pub structured: Option<Value>,
    /// The protocol outcome that this error stands for, if any.
    outcome: Option<Box<Error>>,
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
            outcome: None,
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

    /// Return the answer to the tool call: an error result for the client's
    /// model.
    ///
    /// # Errors
    ///
    /// Returns the protocol outcome when this error came from an [`Error`].
    pub fn into_result(self) -> Result<CallToolResult> {
        if let Some(outcome) = self.outcome {
            return Err(*outcome);
        }
        let result = CallToolResult::error(self.code, self.message);
        Ok(match self.structured {
            Some(structured) => result.with_structured_content(structured),
            None => result,
        })
    }
}

impl From<Error> for ToolError {
    fn from(error: Error) -> Self {
        let mut tool_error = Self::internal(error.to_string());
        tool_error.outcome = Some(Box::new(error));
        tool_error
    }
}

impl From<InputRequiredResult> for ToolError {
    fn from(result: InputRequiredResult) -> Self {
        Error::from(result).into()
    }
}

impl Error {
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
    use serde_json::json;

    use super::*;

    #[test]
    fn a_tool_error_becomes_an_error_result() {
        let result = ToolError::invalid_input("no name")
            .with_structured(json!({"field": "name"}))
            .into_result()
            .unwrap();
        assert!(result.is_error());
        assert_eq!(result.text(), Some("no name"));
        assert_eq!(result.structured_content, Some(json!({"field": "name"})));
    }

    #[test]
    fn a_protocol_outcome_survives_a_tool_error() {
        fn ask() -> ToolResult {
            Err(InputRequiredResult::new()
                .list_roots("roots")
                .with_state(&1)?
                .into())
        }
        let Err(Error::InputRequired(result)) = ask().unwrap_err().into_result() else {
            panic!("the input-required result was lost");
        };
        assert_eq!(result.request_state.as_deref(), Some("1"));

        let closed = ToolError::from(Error::ConnectionClosed).into_result();
        assert!(matches!(closed, Err(Error::ConnectionClosed)));
    }
}
