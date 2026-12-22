//! The two eras of MCP and the wire differences between them.
//!
//! Legacy revisions (2025-11-25 and earlier) open a connection with the
//! `initialize` handshake. Modern revisions (2026-07-28 and later) carry the
//! protocol version and the client capabilities on every request, and mark
//! every result with `resultType`. [`project_modern_result`] gives a shared
//! result its modern wire form, and `legacy::project_legacy_result` its legacy
//! one.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{CacheScope, Implementation};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultType {
    /// A final result. A result without `resultType` is complete.
    Complete,
    /// An interim result that asks the client for input before a retry.
    InputRequired,
    /// A task handle of the Tasks extension.
    Task,
}

impl ResultType {
    /// Return the result type of a result object. An absent field means a
    /// complete result.
    ///
    /// # Errors
    ///
    /// Returns an error when the field is not a string or names no result
    /// type that this implementation knows: such a result is invalid.
    pub fn of(result: &Value) -> serde_json::Result<Self> {
        result
            .get("resultType")
            .map_or(Ok(Self::Complete), Self::deserialize)
    }
}

/// The cache hints that a server puts on a list or discovery result without
/// its own.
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
fn is_cacheable_method(method: &str) -> bool {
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
/// has none.
#[doc(hidden)]
pub fn project_modern_result(
    method: &str,
    result: &mut Map<String, Value>,
    server_info: Option<&Implementation>,
    cache: CacheHints,
) {
    let complete = *result
        .entry("resultType")
        .or_insert_with(|| Value::from("complete"))
        == "complete";
    if complete && is_cacheable_method(method) {
        // The contents of a resource can depend on the user, so hints for the
        // whole server do not apply to them.
        let cache = if method == "resources/read" {
            CacheHints::default()
        } else {
            cache
        };
        result
            .entry("ttlMs")
            .or_insert_with(|| Value::from(cache.ttl_ms));
        result
            .entry("cacheScope")
            .or_insert_with(|| Value::from(cache.scope.as_str()));
    }
    if let Some(server_info) = server_info
        && let Ok(info) = serde_json::to_value(server_info)
        && let Some(meta) = result
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
    {
        meta.entry(META_SERVER_INFO).or_insert(info);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Return the modern wire form of `result`.
    fn modern(method: &str, mut result: Value, info: Option<&Implementation>) -> Value {
        let object = result.as_object_mut().expect("an object result");
        project_modern_result(method, object, info, CacheHints::default());
        result
    }

    #[test]
    fn only_an_absent_result_type_defaults_to_complete() {
        assert_eq!(ResultType::of(&json!({})).unwrap(), ResultType::Complete);
        assert_eq!(
            ResultType::of(&json!({"resultType": "input_required"})).unwrap(),
            ResultType::InputRequired
        );
        assert_eq!(
            serde_json::to_value(ResultType::Task).unwrap(),
            json!("task")
        );
        for invalid in [json!("x"), json!(5), Value::Null] {
            assert!(ResultType::of(&json!({"resultType": invalid})).is_err());
        }
    }

    #[test]
    fn modern_projection_adds_type_cache_hints_and_server_info() {
        let info = Implementation::new("srv", "1.0");
        assert_eq!(
            modern("tools/list", json!({"tools": [{"name": "a"}]}), Some(&info)),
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
        let interim = json!({"resultType": "input_required", "requestState": "s"});
        assert_eq!(modern("resources/read", interim.clone(), None), interim);

        let result = modern(
            "resources/read",
            json!({"contents": [], "ttlMs": 5, "cacheScope": "public"}),
            None,
        );
        assert_eq!(result["ttlMs"], 5);
        assert_eq!(result["cacheScope"], "public");

        assert_eq!(
            modern("tools/call", json!({"content": []}), None),
            json!({"content": [], "resultType": "complete"})
        );
    }

    #[test]
    fn server_wide_cache_hints_do_not_apply_to_resource_contents() {
        let hints = CacheHints {
            ttl_ms: 60_000,
            scope: CacheScope::Public,
        };
        for (method, ttl, scope) in [
            ("server/discover", 60_000, "public"),
            ("tools/list", 60_000, "public"),
            ("prompts/list", 60_000, "public"),
            ("resources/list", 60_000, "public"),
            ("resources/templates/list", 60_000, "public"),
            ("resources/read", 0, "private"),
        ] {
            let mut result = Map::new();
            project_modern_result(method, &mut result, None, hints);
            assert_eq!(result["ttlMs"], ttl, "{method}");
            assert_eq!(result["cacheScope"], scope, "{method}");
        }
    }
}
