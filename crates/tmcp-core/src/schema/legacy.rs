//! The parts of the schema that only the legacy era has: the `initialize`
//! result, the legacy methods and error codes, and the legacy wire form of a
//! result.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Implementation, ProtocolVersion, ServerCapabilities, ServerDescription};
use crate::macros::with_open_meta;

/// Legacy MCP error code for a resource that does not exist. Modern servers
/// use [`INVALID_PARAMS`](super::INVALID_PARAMS) with the URI in `data`;
/// clients accept both.
pub const RESOURCE_NOT_FOUND: i32 = -32002;

/// The answer of a legacy server to an `initialize` request.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitializeResult {
    /// The version of the Model Context Protocol that the server wants to use.
    /// This may not match the version that the client requested. If the
    /// client cannot support this version, it MUST disconnect.
    #[serde(rename = "protocolVersion")]
    pub protocol_version: ProtocolVersion,
    /// Capabilities the server advertises to the client.
    pub capabilities: ServerCapabilities,
    /// Server implementation information.
    #[serde(rename = "serverInfo")]
    pub server_info: Implementation,
    /// Instructions describing how to use the server and its features.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl InitializeResult {
    /// Describe a server to a client that negotiated `protocol_version`.
    pub fn new(description: ServerDescription, protocol_version: ProtocolVersion) -> Self {
        Self {
            protocol_version,
            capabilities: description.capabilities,
            server_info: description
                .server_info
                .unwrap_or_else(|| Implementation::new("", "")),
            instructions: description.instructions,
            _meta: None,
            _extra: Map::new(),
        }
    }
}

impl From<InitializeResult> for ServerDescription {
    fn from(result: InitializeResult) -> Self {
        Self {
            capabilities: result.capabilities,
            server_info: Some(result.server_info),
            instructions: result.instructions,
        }
    }
}

/// Return whether `method` is a request that only the legacy era has.
#[doc(hidden)]
pub fn is_legacy_method(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "ping"
            | "logging/setLevel"
            | "resources/subscribe"
            | "resources/unsubscribe"
    )
}

/// Turn the result of `method` into its legacy wire form.
///
/// The projection removes the fields that only modern revisions define. A
/// legacy revision allows only object-shaped structured output, so it drops a
/// tool `outputSchema` whose root is not an object, and turns a
/// `structuredContent` that is not an object into a block of JSON text, unless
/// the content already has that value as text.
#[doc(hidden)]
pub fn project_legacy_result(method: &str, result: &mut Map<String, Value>) {
    result.remove("resultType");
    result.remove("ttlMs");
    result.remove("cacheScope");
    match method {
        "tools/list" => {
            let tools = result.get_mut("tools").and_then(Value::as_array_mut);
            for tool in tools.into_iter().flatten().filter_map(Value::as_object_mut) {
                if tool
                    .get("outputSchema")
                    .is_some_and(|schema| schema.get("type").is_none_or(|root| root != "object"))
                {
                    tool.remove("outputSchema");
                }
            }
        }
        "tools/call" => {
            if result
                .get("structuredContent")
                .is_some_and(|structured| !structured.is_object())
                && let Some(structured) = result.remove("structuredContent")
            {
                let holds_it = |block: &Value| {
                    block["text"]
                        .as_str()
                        .and_then(|text| serde_json::from_str::<Value>(text).ok())
                        .is_some_and(|value| value == structured)
                };
                let content = result.entry("content").or_insert_with(|| json!([]));
                if let Some(content) = content.as_array_mut()
                    && !content.iter().any(holds_it)
                {
                    content.push(json!({"type": "text", "text": structured.to_string()}));
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Return the legacy wire form of `result`.
    fn legacy(method: &str, mut result: Value) -> Value {
        project_legacy_result(method, result.as_object_mut().expect("an object result"));
        result
    }

    #[test]
    fn a_description_round_trips_through_initialize() {
        let description = ServerDescription::new("srv")
            .with_version("1.2")
            .with_tools()
            .with_instructions("use it");
        let result = InitializeResult::new(description, ProtocolVersion::V2025_11_25);
        assert_eq!(result.protocol_version, ProtocolVersion::V2025_11_25);
        assert_eq!(result.server_info.name, "srv");
        assert_eq!(result.server_info.version, "1.2");
        let back = ServerDescription::from(result);
        assert_eq!(back.instructions.as_deref(), Some("use it"));
        assert!(back.capabilities.tools.is_some());
    }

    #[test]
    fn the_projection_removes_modern_fields_and_non_object_schemas() {
        assert_eq!(
            legacy(
                "tools/list",
                json!({
                    "tools": [
                        {"name": "a", "outputSchema": {"type": "array"}},
                        {"name": "b", "outputSchema": {"type": "object"}}
                    ],
                    "resultType": "complete",
                    "ttlMs": 0,
                    "cacheScope": "public"
                })
            ),
            json!({"tools": [{"name": "a"}, {"name": "b", "outputSchema": {"type": "object"}}]})
        );
    }

    #[test]
    fn the_projection_keeps_non_object_output_as_text() {
        assert_eq!(
            legacy(
                "tools/call",
                json!({"content": [], "structuredContent": [1, 2]})
            ),
            json!({"content": [{"type": "text", "text": "[1,2]"}]})
        );
        assert_eq!(
            legacy(
                "tools/call",
                json!({
                    "content": [{"type": "text", "text": "two numbers"}],
                    "structuredContent": [1, 2]
                })
            ),
            json!({"content": [
                {"type": "text", "text": "two numbers"},
                {"type": "text", "text": "[1,2]"}
            ]})
        );
        let content = json!([{"type": "text", "text": "[1, 2]"}]);
        assert_eq!(
            legacy(
                "tools/call",
                json!({"content": content, "structuredContent": [1, 2]})
            ),
            json!({"content": content})
        );
        let object = json!({"content": [], "structuredContent": {"a": 1}});
        assert_eq!(legacy("tools/call", object.clone()), object);
    }
}
