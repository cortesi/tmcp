//! Tool parameters mirrored into HTTP headers (`x-mcp-header`).
//!
//! A property of a tool's input schema can carry `x-mcp-header: "Name"`.
//! Over Streamable HTTP, a modern client then copies the argument at that
//! property into an `Mcp-Param-Name` header, and the server checks that the
//! header matches the body. This module holds the rules that both sides
//! share: which annotations are valid, and how a value becomes header text.
//! The encoding of the text for the wire belongs to the transport.

use std::collections::HashSet;

use serde_json::{Map, Value};
use thiserror::Error;

/// The schema keyword that mirrors a parameter into a header.
pub const X_MCP_HEADER: &str = "x-mcp-header";
/// The prefix of the header that carries a mirrored parameter.
pub const MCP_PARAM_HEADER_PREFIX: &str = "Mcp-Param-";

/// The schema keywords whose values are instance data, not schemas.
const DATA_KEYWORDS: [&str; 4] = ["const", "default", "enum", "examples"];

/// The largest integer that a double holds exactly with all smaller ones.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// The type of a mirrored parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderParamKind {
    /// A string, sent as it is.
    String,
    /// An integer, sent in decimal and compared numerically.
    Integer,
    /// A boolean, sent as `true` or `false`.
    Boolean,
}

/// A tool parameter that a modern HTTP request mirrors into a header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderParam {
    /// The name portion of the header, as the schema spells it.
    pub name: String,
    /// The chain of `properties` keys from the schema root to the parameter.
    pub path: Vec<String>,
    /// The type of the parameter.
    pub kind: HeaderParamKind,
}

/// A tool whose `x-mcp-header` annotations break the rules.
///
/// A modern HTTP client leaves such a tool out of its tool list.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("tool `{tool}` has an invalid x-mcp-header: {reason}")]
pub struct ToolHeaderError {
    /// The name of the tool.
    pub tool: String,
    /// Why the annotation is invalid.
    pub reason: String,
}

/// A mirrored integer that is too large for a header.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("the integer for the header {header} is outside the range ±(2^53 - 1)")]
pub struct UnsafeInteger {
    /// The full name of the header.
    pub header: String,
}

impl HeaderParam {
    /// Return the full header name, `Mcp-Param-{name}`.
    pub fn header_name(&self) -> String {
        format!("{MCP_PARAM_HEADER_PREFIX}{}", self.name)
    }

    /// Return the argument at the parameter's path as header text, before
    /// any transport encoding. A missing or null argument, or one that is not
    /// a string, integer, or boolean, has no header.
    ///
    /// # Errors
    ///
    /// Returns an error for an integer outside the range that a double holds
    /// exactly, ±(2^53 - 1): a peer may read another value from it.
    pub fn value_in(&self, arguments: Option<&Value>) -> Result<Option<String>, UnsafeInteger> {
        let mut value = arguments;
        for key in &self.path {
            value = value.and_then(|value| value.get(key));
        }
        match value {
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(Value::Bool(flag)) => Ok(Some(flag.to_string())),
            Some(Value::Number(number)) => match number.as_f64() {
                Some(float) if float.fract() != 0.0 => Ok(None),
                _ => match safe_integer(&number.to_string()) {
                    Some(integer) => Ok(Some(integer.to_string())),
                    None => Err(UnsafeInteger {
                        header: self.header_name(),
                    }),
                },
            },
            _ => Ok(None),
        }
    }

    /// Return whether the decoded header text `header` matches the argument
    /// at the parameter's path: both absent, or both present and equal.
    /// Integers compare numerically, so `42.0` matches `42`, and an integer
    /// that `value_in` refuses matches nothing.
    pub fn matches(&self, header: Option<&str>, arguments: Option<&Value>) -> bool {
        let Ok(body) = self.value_in(arguments) else {
            return false;
        };
        match (header, body) {
            (None, None) => true,
            (Some(header), Some(body)) => {
                header == body
                    || (self.kind == HeaderParamKind::Integer
                        && safe_integer(header).is_some_and(|header| header.to_string() == body))
            }
            _ => false,
        }
    }
}

/// Parse a decimal integer, which may have a zero fraction, inside the range
/// that a double holds exactly.
fn safe_integer(text: &str) -> Option<i64> {
    let integer = match text.split_once('.') {
        Some((integer, fraction)) if fraction.bytes().all(|digit| digit == b'0') => integer,
        Some(_) => return None,
        None => text,
    };
    integer
        .parse()
        .ok()
        .filter(|integer: &i64| integer.unsigned_abs() <= MAX_SAFE_INTEGER)
}

/// Return the header parameters of the tool `tool` with input schema
/// `schema`, or why its annotations are invalid. `Tool::header_params` states
/// the rules.
pub(super) fn header_params(
    tool: &str,
    schema: &Value,
) -> Result<Vec<HeaderParam>, ToolHeaderError> {
    let error = |reason| ToolHeaderError {
        tool: tool.to_owned(),
        reason,
    };
    let mut params = Vec::new();
    collect(schema, &mut Vec::new(), true, &mut params).map_err(error)?;
    let mut seen = HashSet::new();
    for param in &params {
        if !seen.insert(param.name.to_ascii_lowercase()) {
            return Err(error(format!(
                "the header name `{}` appears twice",
                param.name
            )));
        }
    }
    Ok(params)
}

/// Collect the annotations of `schema` at `path` into `params`.
///
/// `reachable` holds while every step from the root is a `properties` key;
/// an annotation elsewhere is an error.
fn collect(
    schema: &Value,
    path: &mut Vec<String>,
    reachable: bool,
    params: &mut Vec<HeaderParam>,
) -> Result<(), String> {
    let Value::Object(map) = schema else {
        return Ok(());
    };
    if let Some(annotation) = map.get(X_MCP_HEADER) {
        params.push(annotated(map, annotation, path, reachable)?);
    }
    for (keyword, child) in map {
        if DATA_KEYWORDS.contains(&keyword.as_str()) {
            continue;
        }
        if keyword == "properties"
            && let Value::Object(properties) = child
        {
            for (name, property) in properties {
                path.push(name.clone());
                collect(property, path, reachable, params)?;
                path.pop();
            }
            continue;
        }
        match child {
            Value::Object(_) => collect(child, path, false, params)?,
            Value::Array(items) => {
                for item in items {
                    collect(item, path, false, params)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Return the parameter of one annotated property schema.
fn annotated(
    property: &Map<String, Value>,
    annotation: &Value,
    path: &[String],
    reachable: bool,
) -> Result<HeaderParam, String> {
    let location = if path.is_empty() {
        "the schema root".to_owned()
    } else {
        format!("property `{}`", path.join("."))
    };
    if !reachable || path.is_empty() {
        return Err(format!(
            "the annotation on {location} is not reachable through `properties` alone"
        ));
    }
    let Some(name) = annotation.as_str() else {
        return Err(format!("the annotation on {location} is not a string"));
    };
    if name.is_empty() || !name.bytes().all(is_tchar) {
        return Err(format!(
            "the header name `{name}` on {location} is not an HTTP token"
        ));
    }
    let kind = kind_of(property.get("type"))
        .ok_or_else(|| format!("{location} is not a string, integer, or boolean"))?;
    Ok(HeaderParam {
        name: name.to_owned(),
        path: path.to_vec(),
        kind,
    })
}

/// Return the kind of a property `type`: one primitive type, optionally
/// with `null`.
fn kind_of(schema_type: Option<&Value>) -> Option<HeaderParamKind> {
    let kind = |name: &str| match name {
        "string" => Some(HeaderParamKind::String),
        "integer" => Some(HeaderParamKind::Integer),
        "boolean" => Some(HeaderParamKind::Boolean),
        _ => None,
    };
    match schema_type? {
        Value::String(name) => kind(name),
        Value::Array(names) => {
            let mut kinds = names
                .iter()
                .filter(|name| name.as_str() != Some("null"))
                .map(|name| name.as_str().and_then(kind));
            match (kinds.next(), kinds.next()) {
                (Some(only), None) => only,
                _ => None,
            }
        }
        _ => None,
    }
}

/// Return whether `byte` is a `tchar` of RFC 9110.
fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schema::{Tool, ToolSchema};

    fn tool(schema: Value) -> Tool {
        Tool::new("t", ToolSchema(schema))
    }

    #[test]
    fn annotations_on_properties_become_parameters() {
        let params = tool(json!({
            "type": "object",
            "properties": {
                "region": {"type": "string", "x-mcp-header": "Region"},
                "options": {
                    "type": "object",
                    "properties": {"dry": {"type": ["boolean", "null"], "x-mcp-header": "Dry-Run"}}
                },
                "limit": {"type": "integer", "x-mcp-header": "Limit"},
                "query": {"type": "string", "enum": [{"x-mcp-header": "data, not schema"}]}
            }
        }))
        .header_params()
        .unwrap();
        let names: Vec<_> = params.iter().map(|param| param.header_name()).collect();
        assert_eq!(
            names,
            ["Mcp-Param-Limit", "Mcp-Param-Dry-Run", "Mcp-Param-Region"]
        );
        assert_eq!(params[1].path, ["options", "dry"]);
        assert_eq!(params[1].kind, HeaderParamKind::Boolean);
    }

    #[test]
    fn invalid_annotations_name_the_tool_and_the_reason() {
        for (schema, reason) in [
            (
                json!({"type": "object", "properties": {
                    "a": {"type": "string", "x-mcp-header": "X"},
                    "b": {"type": "string", "x-mcp-header": "x"}}}),
                "appears twice",
            ),
            (
                json!({"type": "object", "properties": {"a": {"type": "number", "x-mcp-header": "A"}}}),
                "not a string, integer, or boolean",
            ),
            (
                json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": "Bad Name"}}}),
                "not an HTTP token",
            ),
            (
                json!({"type": "object", "properties": {"a": {"type": "string", "x-mcp-header": ""}}}),
                "not an HTTP token",
            ),
            (
                json!({"type": "object", "properties": {"a": {"type": "array",
                    "items": {"type": "string", "x-mcp-header": "A"}}}}),
                "not reachable",
            ),
            (
                json!({"type": "object", "oneOf": [{"properties": {"a": {"type": "string", "x-mcp-header": "A"}}}]}),
                "not reachable",
            ),
            (
                json!({"type": "object", "$defs": {"a": {"type": "string", "x-mcp-header": "A"}}}),
                "not reachable",
            ),
        ] {
            let error = tool(schema).header_params().unwrap_err();
            assert_eq!(error.tool, "t");
            assert!(error.reason.contains(reason), "{error}");
        }
    }

    #[test]
    fn values_become_header_text_and_compare_by_kind() {
        let param = |kind| HeaderParam {
            name: "P".to_owned(),
            path: vec!["outer".to_owned(), "p".to_owned()],
            kind,
        };
        let args = |value: Value| json!({"outer": {"p": value}});
        let string = param(HeaderParamKind::String);
        assert_eq!(
            string
                .value_in(Some(&args(json!("us-west1"))))
                .unwrap()
                .as_deref(),
            Some("us-west1")
        );
        assert_eq!(string.value_in(Some(&args(Value::Null))).unwrap(), None);
        assert_eq!(string.value_in(Some(&json!({}))).unwrap(), None);
        assert_eq!(string.value_in(None).unwrap(), None);

        let integer = param(HeaderParamKind::Integer);
        assert_eq!(
            integer.value_in(Some(&args(json!(-7)))).unwrap().as_deref(),
            Some("-7")
        );
        assert!(integer.matches(Some("42.0"), Some(&args(json!(42)))));
        assert!(!integer.matches(Some("43"), Some(&args(json!(42)))));

        let boolean = param(HeaderParamKind::Boolean);
        assert_eq!(
            boolean
                .value_in(Some(&args(json!(true))))
                .unwrap()
                .as_deref(),
            Some("true")
        );
        assert!(!boolean.matches(Some("True"), Some(&args(json!(true)))));

        assert!(string.matches(None, Some(&json!({}))));
        assert!(!string.matches(None, Some(&args(json!("x")))));
        assert!(!string.matches(Some("x"), Some(&json!({}))));
    }

    #[test]
    fn integers_compare_exactly_within_the_safe_range() {
        let param = HeaderParam {
            name: "P".to_owned(),
            path: vec!["p".to_owned()],
            kind: HeaderParamKind::Integer,
        };
        let largest = 9_007_199_254_740_991_i64;
        for safe in [largest, -largest] {
            let args = json!({"p": safe});
            assert_eq!(param.value_in(Some(&args)).unwrap(), Some(safe.to_string()));
            assert!(param.matches(Some(&safe.to_string()), Some(&args)));
            assert!(!param.matches(Some(&(safe + 1).to_string()), Some(&args)));
        }
        for unsafe_integer in [
            json!(largest + 1),
            json!(-largest - 1),
            json!(u64::MAX),
            json!(1e300),
        ] {
            let args = json!({"p": unsafe_integer});
            assert!(param.value_in(Some(&args)).is_err(), "{args}");
            assert!(!param.matches(Some("9007199254740993"), Some(&args)));
        }
        assert_eq!(
            param
                .value_in(Some(&json!({"p": 42.0})))
                .unwrap()
                .as_deref(),
            Some("42")
        );
        assert!(!param.matches(Some("42.5"), Some(&json!({"p": 42}))));
    }
}
