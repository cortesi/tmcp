//! What both halves of the HTTP transport read from a message for its
//! headers: the encoding of header values, the mirrored name of a request,
//! and the request that a cancellation names.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tmcp::schema::{JSONRPCNotification, JSONRPCRequest, RequestId};

/// The header that states the protocol version of a message.
pub const PROTOCOL_VERSION: &str = "MCP-Protocol-Version";
/// The header that names the session of a legacy message.
pub const SESSION_ID: &str = "Mcp-Session-Id";

/// The prefix of a Base64-encoded header value.
const SENTINEL_PREFIX: &str = "=?base64?";
/// The suffix of a Base64-encoded header value.
const SENTINEL_SUFFIX: &str = "?=";

/// Encode a header value: as it is when it is safe plain ASCII, and else in
/// the Base64 sentinel form.
pub fn encode_header_value(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .bytes()
            .all(|byte| matches!(byte, 0x20..=0x7e | b'\t'))
        && !value.starts_with([' ', '\t'])
        && !value.ends_with([' ', '\t'])
        && !(value.starts_with(SENTINEL_PREFIX) && value.ends_with(SENTINEL_SUFFIX));
    if safe {
        value.to_owned()
    } else {
        format!(
            "{SENTINEL_PREFIX}{}{SENTINEL_SUFFIX}",
            STANDARD.encode(value)
        )
    }
}

/// Decode a header value in plain or Base64 sentinel form.
pub fn decode_header_value(value: &str) -> Option<String> {
    match value
        .strip_prefix(SENTINEL_PREFIX)
        .and_then(|rest| rest.strip_suffix(SENTINEL_SUFFIX))
    {
        Some(encoded) => STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        None => Some(value.to_owned()),
    }
}

/// Return the body value that the `Mcp-Name` header mirrors for a request.
pub fn mirrored_name(request: &JSONRPCRequest) -> Option<String> {
    let field = match request.request.method.as_str() {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "taskId",
        _ => return None,
    };
    request
        .request
        .params
        .as_ref()?
        .other
        .get(field)?
        .as_str()
        .map(str::to_owned)
}

/// Return the request that a `notifications/cancelled` names.
pub fn cancelled_request(notification: &JSONRPCNotification) -> Option<RequestId> {
    if notification.notification.method != "notifications/cancelled" {
        return None;
    }
    let params = notification.notification.params.as_ref()?;
    serde_json::from_value(params.other.get("requestId")?.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_encode_when_unsafe() {
        assert_eq!(encode_header_value("us-west1"), "us-west1");
        assert_eq!(
            encode_header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(encode_header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(
            encode_header_value("line1\nline2"),
            "=?base64?bGluZTEKbGluZTI=?="
        );
        assert_eq!(
            encode_header_value("=?base64?literal?="),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
        for value in ["us-west1", "Hello, 世界", " padded ", "=?base64?literal?="] {
            assert_eq!(
                decode_header_value(&encode_header_value(value)).as_deref(),
                Some(value)
            );
        }
    }

    #[test]
    fn a_cancellation_names_its_request() {
        let notification = |method: &str, id: serde_json::Value| {
            serde_json::from_value::<JSONRPCNotification>(serde_json::json!({
                "jsonrpc": "2.0", "method": method, "params": {"requestId": id},
            }))
            .unwrap()
        };
        for (id, expected) in [
            (serde_json::json!(3), RequestId::Number(3)),
            (
                serde_json::json!("abc"),
                RequestId::String("abc".to_owned()),
            ),
        ] {
            assert_eq!(
                cancelled_request(&notification("notifications/cancelled", id)),
                Some(expected)
            );
        }
        assert_eq!(
            cancelled_request(&notification("notifications/progress", 3.into())),
            None
        );
    }
}
