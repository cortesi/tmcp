//! The two eras of MCP and the wire differences between them.
//!
//! Legacy revisions (2025-11-25 and earlier) open a connection with the
//! `initialize` handshake. Modern revisions (2026-07-28 and later) carry the
//! protocol version and the client capabilities on every request, and mark
//! every result with `resultType`. The projection functions turn one shared
//! value into the wire form of one era.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::{CacheScope, Implementation};

/// The `_meta` key of the protocol version of a modern request.
pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// The `_meta` key of the client capabilities of a modern request.
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
/// The `_meta` key of the client software of a modern request.
pub const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
/// The `_meta` key of the log level of a modern request.
pub const META_LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
/// The `_meta` key of the server software on a modern result.
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
/// The `_meta` key that ties a notification to its subscription.
pub const META_SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

/// The era of an MCP protocol revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Era {
    /// Revisions that open a connection with `initialize` (2025-11-25 and
    /// earlier).
    Legacy,
    /// Revisions that carry version and capabilities on each request
    /// (2026-07-28 and later).
    Modern,
}

/// The kind of a result, from its `resultType` field.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum ResultType {
    /// A final result. A legacy result without `resultType` is complete.
    #[default]
    Complete,
    /// An interim result that asks the client for input before a retry.
    InputRequired,
    /// A task handle of the Tasks extension.
    Task,
    /// A value that this implementation does not know.
    Other(String),
}

impl ResultType {
    /// Return the wire value of the result type.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Complete => "complete",
            Self::InputRequired => "input_required",
            Self::Task => "task",
            Self::Other(value) => value,
        }
    }

    /// Return the result type of a result object. An absent field means a
    /// complete result.
    pub fn of(result: &Value) -> Self {
        match result.get("resultType").and_then(Value::as_str) {
            None => Self::Complete,
            Some(value) => Self::from(value),
        }
    }
}

impl From<&str> for ResultType {
    fn from(value: &str) -> Self {
        match value {
            "complete" => Self::Complete,
            "input_required" => Self::InputRequired,
            "task" => Self::Task,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl Serialize for ResultType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ResultType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from(value.as_str()))
    }
}

/// The cache hints that a server puts on a cacheable result without its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheHints {
    /// How long the client may treat the result as fresh, in milliseconds.
    pub ttl_ms: u64,
    /// Who may cache the result.
    pub scope: CacheScope,
}

impl Default for CacheHints {
    /// No freshness, and no sharing across authorization contexts: hints that
    /// are always safe.
    fn default() -> Self {
        Self {
            ttl_ms: 0,
            scope: CacheScope::Private,
        }
    }
}

/// Return whether a complete result of `method` carries cache hints.
pub fn is_cacheable_method(method: &str) -> bool {
    matches!(
        method,
        "server/discover"
            | "tools/list"
            | "prompts/list"
            | "resources/list"
            | "resources/templates/list"
            | "resources/read"
    )
}

/// Turn the result of `method` into its modern wire form.
///
/// The projection adds `resultType: "complete"` when the result has no type,
/// the cache hints of a cacheable complete result that has none, and the
/// server software under `_meta` when `server_info` is given and the result
/// has none. It removes the fields that only legacy revisions define.
pub fn project_modern_result(
    method: &str,
    result: &mut Value,
    server_info: Option<&Implementation>,
    cache: CacheHints,
) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    let result_type = match object.get("resultType").and_then(Value::as_str) {
        Some(value) => ResultType::from(value),
        None => {
            object.insert("resultType".to_owned(), Value::from("complete"));
            ResultType::Complete
        }
    };
    if result_type == ResultType::Complete && is_cacheable_method(method) {
        object
            .entry("ttlMs")
            .or_insert_with(|| Value::from(cache.ttl_ms));
        object
            .entry("cacheScope")
            .or_insert_with(|| Value::from(cache.scope.as_str()));
    }
    if let Some(server_info) = server_info
        && let Ok(info) = serde_json::to_value(server_info)
    {
        let meta = object
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(meta) = meta.as_object_mut() {
            meta.entry(META_SERVER_INFO).or_insert(info);
        }
    }
    if method == "tools/list"
        && let Some(tools) = object.get_mut("tools").and_then(Value::as_array_mut)
    {
        for tool in tools.iter_mut().filter_map(Value::as_object_mut) {
            tool.remove("execution");
        }
    }
}

/// Turn the result of `method` into its legacy wire form.
///
/// The projection removes the fields that only modern revisions define. A
/// legacy revision allows only object-shaped structured output, so it drops a
/// tool `outputSchema` whose root is not an object, and a `structuredContent`
/// that is not an object. The text content of a tool result stays.
pub fn project_legacy_result(method: &str, result: &mut Value) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    object.remove("resultType");
    object.remove("ttlMs");
    object.remove("cacheScope");
    match method {
        "tools/list" => {
            if let Some(tools) = object.get_mut("tools").and_then(Value::as_array_mut) {
                for tool in tools.iter_mut().filter_map(Value::as_object_mut) {
                    let object_output = tool.get("outputSchema").is_none_or(|schema| {
                        schema.get("type").and_then(Value::as_str) == Some("object")
                    });
                    if !object_output {
                        tool.remove("outputSchema");
                    }
                }
            }
        }
        "tools/call"
            if object
                .get("structuredContent")
                .is_some_and(|content| !content.is_object()) =>
        {
            object.remove("structuredContent");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn result_type_defaults_to_complete() {
        assert_eq!(ResultType::of(&json!({})), ResultType::Complete);
        assert_eq!(
            ResultType::of(&json!({"resultType": "input_required"})),
            ResultType::InputRequired
        );
        assert_eq!(
            ResultType::of(&json!({"resultType": "x"})),
            ResultType::Other("x".to_owned())
        );
        assert_eq!(
            serde_json::to_value(ResultType::Task).unwrap(),
            json!("task")
        );
    }

    #[test]
    fn modern_projection_adds_type_cache_hints_and_server_info() {
        let mut result =
            json!({"tools": [{"name": "a", "execution": {"taskSupport": "optional"}}]});
        let info = Implementation::new("srv", "1.0");
        project_modern_result(
            "tools/list",
            &mut result,
            Some(&info),
            CacheHints::default(),
        );
        assert_eq!(
            result,
            json!({
                "tools": [{"name": "a"}],
                "resultType": "complete",
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {META_SERVER_INFO: {"name": "srv", "version": "1.0"}}
            })
        );
    }

    #[test]
    fn modern_projection_keeps_existing_fields() {
        let mut result = json!({
            "resultType": "input_required",
            "requestState": "s"
        });
        project_modern_result("resources/read", &mut result, None, CacheHints::default());
        assert_eq!(
            result,
            json!({"resultType": "input_required", "requestState": "s"})
        );

        let mut result = json!({"contents": [], "ttlMs": 5, "cacheScope": "public"});
        project_modern_result("resources/read", &mut result, None, CacheHints::default());
        assert_eq!(result["ttlMs"], 5);
        assert_eq!(result["cacheScope"], "public");

        let mut result = json!({"content": []});
        project_modern_result("tools/call", &mut result, None, CacheHints::default());
        assert_eq!(result, json!({"content": [], "resultType": "complete"}));
    }

    #[test]
    fn legacy_projection_removes_modern_fields_and_non_object_output() {
        let mut result = json!({
            "tools": [
                {"name": "a", "outputSchema": {"type": "array"}},
                {"name": "b", "outputSchema": {"type": "object"}}
            ],
            "resultType": "complete",
            "ttlMs": 0,
            "cacheScope": "public"
        });
        project_legacy_result("tools/list", &mut result);
        assert_eq!(
            result,
            json!({"tools": [{"name": "a"}, {"name": "b", "outputSchema": {"type": "object"}}]})
        );

        let mut result = json!({"content": [], "structuredContent": [1, 2]});
        project_legacy_result("tools/call", &mut result);
        assert_eq!(result, json!({"content": []}));
    }
}
