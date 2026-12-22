use serde_json::Value;

use crate::schema::{CallToolResponse, CallToolResult};

/// Convert a response type into a tool result with structured content.
pub trait ToolResponse {
    /// Convert this response into a tool result.
    fn into_call_tool_result(self) -> CallToolResult;
}

impl<T: ToolResponse> From<T> for CallToolResult {
    fn from(value: T) -> Self {
        value.into_call_tool_result()
    }
}

impl ToolResponse for Value {
    fn into_call_tool_result(self) -> CallToolResult {
        CallToolResult::new()
            .with_text_content(self.to_string())
            .with_structured_content(self)
    }
}

impl<T: ToolResponse> From<T> for CallToolResponse {
    fn from(value: T) -> Self {
        Self::Result(value.into_call_tool_result())
    }
}
