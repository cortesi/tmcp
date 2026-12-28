use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{
    Error, Result,
    schema::{self, *},
};

/// Parse a typed inbound request from its JSON-RPC method and params.
///
/// The wire `params` object and its `_meta` are folded back into one object
/// (alongside `method`) so the method-tagged enums can deserialize it.
pub fn parse_typed_request<T>(method: &str, params: Option<RequestParams>) -> Result<T>
where
    T: DeserializeOwned,
{
    let mut object = params.map(params_object).transpose()?.unwrap_or_default();
    // A param can have the name `method`, and the envelope names the method.
    object.insert("method".to_string(), Value::String(method.to_string()));
    serde_json::from_value(Value::Object(object)).map_err(|err| classify_parse_error(method, &err))
}

/// Fold the `_meta` of request params back into one params object, as the
/// wire carries it.
pub fn params_object(params: RequestParams) -> Result<serde_json::Map<String, Value>> {
    let mut object = params.other;
    if let Some(meta) = params._meta {
        object.insert("_meta".to_string(), serde_json::to_value(meta)?);
    }
    Ok(object)
}

/// Split a params object into the `_meta` and the other params of a request.
/// A `_meta` value that is not valid request metadata is dropped.
pub fn request_params(mut object: serde_json::Map<String, Value>) -> Option<RequestParams> {
    let meta = object
        .remove("_meta")
        .and_then(|value| serde_json::from_value::<RequestMeta>(value).ok());
    if object.is_empty() && meta.is_none() {
        None
    } else {
        Some(RequestParams {
            _meta: meta,
            other: object,
        })
    }
}

/// Parse a typed inbound notification from its JSON-RPC envelope.
///
/// `_meta` is preserved and folded back into the object so typed
/// notifications that model it can capture it.
pub fn parse_typed_notification<T>(notification: Notification) -> Result<T>
where
    T: DeserializeOwned,
{
    let method = notification.method;
    let params = notification.params.unwrap_or_default();
    let mut object = params.other;
    if let Some(meta) = params._meta {
        object.insert("_meta".to_string(), Value::Object(meta));
    }
    object.insert("method".to_string(), Value::String(method.clone()));
    serde_json::from_value(Value::Object(object)).map_err(|err| classify_parse_error(&method, &err))
}

/// Classify a deserialization failure as method-not-found or invalid params.
///
/// The method-tagged enums report an unknown method as serde's "unknown
/// variant" error naming the method itself; matching on the quoted method
/// name avoids misclassifying unknown variants nested inside valid params.
fn classify_parse_error(method: &str, err: &serde_json::Error) -> Error {
    if err
        .to_string()
        .contains(&format!("unknown variant `{method}`"))
    {
        Error::MethodNotFound(method.to_string())
    } else {
        Error::InvalidParams(format!("Invalid parameters for {method}: {err}"))
    }
}

/// Create a JSONRPC notification from a typed notification.
pub fn create_jsonrpc_notification<T>(notification: &T) -> JSONRPCNotification
where
    T: serde::Serialize + NotificationTrait,
{
    let method = notification.method();
    let params = match serde_json::to_value(notification) {
        Ok(Value::Object(mut object)) => {
            object.remove("method");
            let meta = match object.remove("_meta") {
                Some(Value::Object(map)) => Some(map),
                _ => None,
            };
            if object.is_empty() && meta.is_none() {
                None
            } else {
                Some(NotificationParams {
                    _meta: meta,
                    other: object,
                })
            }
        }
        _ => None,
    };

    JSONRPCNotification {
        jsonrpc: JSONRPC_VERSION.to_string(),
        notification: Notification { method, params },
    }
}

/// Return the wire message of a server notification.
pub fn notification_message(notification: &ServerNotification) -> JSONRPCMessage {
    JSONRPCMessage::Notification(create_jsonrpc_notification(notification))
}

/// Return the response of a modern request that `error` answers.
pub fn error_response(id: RequestId, error: Error) -> JSONRPCResponse {
    jsonrpc_response_in::<()>(Era::Modern, id, Err(error))
}

/// Trait to identify notification types and their methods.
pub trait NotificationTrait: serde::Serialize {
    /// Return the JSON-RPC method name for this notification.
    fn method(&self) -> String;
}

// Implement NotificationTrait for server notifications
impl NotificationTrait for schema::ServerNotification {
    fn method(&self) -> String {
        match self {
            Self::ToolListChanged { .. } => "notifications/tools/list_changed".to_string(),
            Self::ResourceListChanged { .. } => "notifications/resources/list_changed".to_string(),
            Self::PromptListChanged { .. } => "notifications/prompts/list_changed".to_string(),
            Self::ElicitationComplete { .. } => "notifications/elicitation/complete".to_string(),
            Self::SubscriptionsAcknowledged { .. } => {
                "notifications/subscriptions/acknowledged".to_string()
            }
            Self::TaskStatus { .. } => "notifications/tasks".to_string(),
            Self::ResourceUpdated { .. } => "notifications/resources/updated".to_string(),
            Self::LoggingMessage { .. } => "notifications/message".to_string(),
            Self::Progress { .. } => "notifications/progress".to_string(),
            Self::Cancelled { .. } => "notifications/cancelled".to_string(),
        }
    }
}

// Implement NotificationTrait for client notifications
impl NotificationTrait for schema::ClientNotification {
    fn method(&self) -> String {
        match self {
            Self::Initialized { .. } => "notifications/initialized".to_string(),
            Self::RootsListChanged { .. } => "notifications/roots/list_changed".to_string(),
            Self::Cancelled { .. } => "notifications/cancelled".to_string(),
            Self::Progress { .. } => "notifications/progress".to_string(),
        }
    }
}

/// Convert a Result<T> to the JSON-RPC response that a transport carries,
/// with the error codes of the legacy era.
pub fn jsonrpc_response<T>(id: RequestId, result: Result<T>) -> JSONRPCResponse
where
    T: serde::Serialize,
{
    jsonrpc_response_in(Era::Legacy, id, result)
}

/// Convert a Result<T> to the JSON-RPC response that a transport carries,
/// with the error codes of `era`.
pub fn jsonrpc_response_in<T>(era: Era, id: RequestId, result: Result<T>) -> JSONRPCResponse
where
    T: serde::Serialize,
{
    match result.and_then(|value| result_object(serde_json::to_value(value)?)) {
        Ok(other) => JSONRPCResponse::Result(JSONRPCResultResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: schema::JSONRPCResult { _meta: None, other },
        }),
        Err(error) => JSONRPCResponse::Error(JSONRPCErrorResponse {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id),
            error: error_object(era, &error),
        }),
    }
}

/// Return the object of a result.
///
/// # Errors
///
/// Returns an internal error for any other JSON value: a handler returned
/// something that no JSON-RPC result can carry.
pub fn result_object(result: Value) -> Result<serde_json::Map<String, Value>> {
    match result {
        Value::Object(object) => Ok(object),
        other => Err(Error::InternalError(format!(
            "a result must be a JSON object, not {other}"
        ))),
    }
}

/// Map an error to its JSON-RPC error object in `era`.
///
/// A missing resource is `-32002` in the legacy era and invalid params in the
/// modern era, with the URI in `data` in both. An [`Error::Response`] is its
/// own object. Errors without a specific protocol code use `INTERNAL_ERROR`.
pub fn error_object(era: Era, error: &Error) -> ErrorObject {
    let (code, message, data) = match error {
        Error::Response(error) => return error.as_ref().clone(),
        Error::ResourceNotFound { uri } => (
            match era {
                Era::Legacy => legacy::RESOURCE_NOT_FOUND,
                Era::Modern => INVALID_PARAMS,
            },
            "Resource not found".to_string(),
            Some(serde_json::json!({ "uri": uri })),
        ),
        Error::UnsupportedProtocolVersion {
            supported,
            requested,
        } => (
            UNSUPPORTED_PROTOCOL_VERSION,
            format!(
                "Unsupported protocol version {requested}; supported versions: {}",
                supported.join(", ")
            ),
            serde_json::to_value(UnsupportedProtocolVersionData {
                supported: supported.clone(),
                requested: requested.clone(),
            })
            .ok(),
        ),
        Error::MissingClientCapability(capabilities) => (
            MISSING_REQUIRED_CLIENT_CAPABILITY,
            error.to_string(),
            serde_json::to_value(MissingClientCapabilityData {
                required_capabilities: capabilities.as_ref().clone(),
            })
            .ok(),
        ),
        Error::HeaderMismatch(message) => {
            (HEADER_MISMATCH, format!("Header mismatch: {message}"), None)
        }
        Error::InputRejected(_) => (INVALID_PARAMS, error.to_string(), None),
        Error::ToolNotFound(tool_name) => {
            (INVALID_PARAMS, format!("Unknown tool: {tool_name}"), None)
        }
        Error::PromptNotFound(prompt_name) => (
            INVALID_PARAMS,
            format!("Unknown prompt: {prompt_name}"),
            None,
        ),
        Error::MethodNotFound(method_name) => (
            METHOD_NOT_FOUND,
            format!("Method not found: {method_name}"),
            None,
        ),
        Error::InvalidParams(message) => (
            INVALID_PARAMS,
            format!("Invalid parameters: {message}"),
            None,
        ),
        Error::PayloadTooLarge { .. } => (INVALID_PARAMS, error.to_string(), None),
        Error::InvalidRequest(msg) => (INVALID_REQUEST, format!("Invalid request: {msg}"), None),
        Error::GroupNotFound(group) => (INVALID_PARAMS, format!("Group not found: {group}"), None),
        Error::GroupInactive { group, parent } => (
            INVALID_PARAMS,
            format!("Group '{group}' requires active parent '{parent}'"),
            None,
        ),
        _ => (INTERNAL_ERROR, error.to_string(), None),
    };
    ErrorObject {
        code,
        message,
        data,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_method_param_does_not_replace_the_method() {
        let params = json!({"method": "tools/call", "name": "echo"});
        let params = serde_json::from_value(params).expect("params");
        let request: ClientRequest =
            parse_typed_request("tools/list", Some(params)).expect("a request");
        assert!(
            matches!(request, ClientRequest::ListTools { .. }),
            "{request:?}"
        );

        let params = json!({"method": "notifications/cancelled", "requestId": 1});
        let notification: ClientNotification = parse_typed_notification(Notification {
            method: "notifications/roots/list_changed".to_owned(),
            params: Some(serde_json::from_value(params).expect("params")),
        })
        .expect("a notification");
        assert!(
            matches!(notification, ClientNotification::RootsListChanged { .. }),
            "{notification:?}"
        );
    }
}
