//! The tool catalog of the HTTP client: the header parameters of each tool
//! that a modern `tools/list` named.
//!
//! A modern `tools/call` mirrors the annotated arguments of its tool into
//! `Mcp-Param-*` headers, so the client must know the tool's input schema.
//! The catalog learns it from the `tools/list` results that pass through the
//! transport, and removes from those results each tool whose annotations
//! break the rules. A change of the tool list clears it. A stale entry needs
//! no expiry: the server refuses a call whose headers do not match, and the
//! client then lists the tools again and retries once.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use serde_json::{Map, Value};
use tmcp::{
    Error, Result,
    schema::{HeaderParam, JSONRPCMessage, JSONRPCRequest, JSONRPCResponse, Tool},
};
use tracing::warn;

use super::headers::encode_header_value;

/// The header parameters of the tools that the client has listed.
#[derive(Default)]
pub struct ToolCatalog {
    /// The header parameters of each tool, by name.
    tools: Mutex<HashMap<String, Arc<[HeaderParam]>>>,
}

impl ToolCatalog {
    /// Observe one inbound `message` that answers or accompanies the
    /// outbound `request`: record the tools of a modern `tools/list` result,
    /// and forget them all on a tool list change.
    pub fn observe(&self, request: &JSONRPCMessage, message: &mut JSONRPCMessage) {
        match message {
            JSONRPCMessage::Notification(notification)
                if notification.notification.method == "notifications/tools/list_changed" =>
            {
                self.lock().clear();
            }
            JSONRPCMessage::Response(JSONRPCResponse::Result(response))
                if is_modern_tools_list(request) =>
            {
                self.record(&mut response.result.other);
            }
            _ => {}
        }
    }

    /// Record the tools of one `tools/list` result, and remove each tool
    /// whose `x-mcp-header` annotations break the rules.
    pub fn record(&self, result: &mut Map<String, Value>) {
        let Some(Value::Array(tools)) = result.get_mut("tools") else {
            return;
        };
        let mut catalog = self.lock();
        tools.retain(|value| {
            // A tool that does not decode fails in the client's own decoding.
            let Ok(tool) = serde_json::from_value::<Tool>(value.clone()) else {
                return true;
            };
            match tool.header_params() {
                Ok(params) => {
                    catalog.insert(tool.name, params.into());
                    true
                }
                Err(error) => {
                    warn!("leaving out a tool: {error}");
                    false
                }
            }
        });
    }

    /// Return the `Mcp-Param-*` headers of a modern `tools/call`, with their
    /// values encoded for the wire. A tool that the catalog lacks has none.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidParams`] for an integer argument that a header
    /// cannot carry exactly.
    pub fn headers(&self, request: &JSONRPCRequest) -> Result<Vec<(String, String)>> {
        if request.request.method != "tools/call" {
            return Ok(Vec::new());
        }
        let params = request.request.params.as_ref();
        let Some(name) = params
            .and_then(|params| params.other.get("name"))
            .and_then(Value::as_str)
        else {
            return Ok(Vec::new());
        };
        let Some(tool_params) = self.lock().get(name).cloned() else {
            return Ok(Vec::new());
        };
        let arguments = params.and_then(|params| params.other.get("arguments"));
        tool_params
            .iter()
            .filter_map(|param| {
                let value = param
                    .value_in(arguments)
                    .map_err(|error| Error::InvalidParams(error.to_string()))
                    .transpose()?;
                Some(value.map(|value| (param.header_name(), encode_header_value(&value))))
            })
            .collect()
    }

    /// Lock the catalog.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<[HeaderParam]>>> {
        self.tools.lock().expect("the tool catalog is not poisoned")
    }
}

/// Return whether `request` is a modern `tools/list`.
fn is_modern_tools_list(request: &JSONRPCMessage) -> bool {
    let JSONRPCMessage::Request(request) = request else {
        return false;
    };
    request.request.method == "tools/list"
        && request
            .request
            .params
            .as_ref()
            .and_then(|params| params._meta.as_ref())
            .is_some_and(|meta| meta.protocol_version.is_some())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn message(value: Value) -> JSONRPCMessage {
        serde_json::from_value(value).unwrap()
    }

    fn modern_request(method: &str, params: Value) -> JSONRPCMessage {
        let mut params = params;
        params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28"});
        message(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
    }

    #[test]
    fn listed_tools_give_calls_their_headers() {
        let catalog = ToolCatalog::default();
        let list = modern_request("tools/list", json!({}));
        let mut result = message(json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": [
            {"name": "sql", "inputSchema": {"type": "object", "properties": {
                "region": {"type": "string", "x-mcp-header": "Region"},
                "query": {"type": "string"}}}},
            {"name": "bad", "inputSchema": {"type": "object", "properties": {
                "n": {"type": "number", "x-mcp-header": "N"}}}}
        ]}}));
        catalog.observe(&list, &mut result);
        let JSONRPCMessage::Response(JSONRPCResponse::Result(response)) = &result else {
            panic!("a result");
        };
        assert_eq!(response.result.other["tools"].as_array().unwrap().len(), 1);

        let JSONRPCMessage::Request(call) = modern_request(
            "tools/call",
            json!({"name": "sql", "arguments": {"region": "Hello, 世界", "query": "x"}}),
        ) else {
            panic!("a request");
        };
        assert_eq!(
            catalog.headers(&call).unwrap(),
            [(
                "Mcp-Param-Region".to_owned(),
                "=?base64?SGVsbG8sIOS4lueVjA==?=".to_owned()
            )]
        );

        let mut changed = message(json!({
            "jsonrpc": "2.0", "method": "notifications/tools/list_changed"
        }));
        catalog.observe(&list, &mut changed);
        assert!(catalog.headers(&call).unwrap().is_empty());
    }
}
