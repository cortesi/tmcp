//! Server discovery: the `server/discover` result, cache hints, and the
//! era-neutral description of a server.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::*;
use crate::macros::with_open_meta;

/// Who may cache a cacheable result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheScope {
    /// The result holds no user-specific data, and any cache may share it.
    Public,
    /// The result may be reused only within the same authorization context.
    Private,
}

impl CacheScope {
    /// Return the wire value of the scope.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

/// The result of a `server/discover` request.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverResult {
    /// The protocol versions that the server supports.
    #[serde(rename = "supportedVersions")]
    pub supported_versions: Vec<ProtocolVersion>,
    /// The capabilities of the server.
    pub capabilities: ServerCapabilities,
    /// Guidance for a model on how to use the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// How long the client may treat the result as fresh, in milliseconds.
    #[serde(rename = "ttlMs", skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    /// Who may cache the result.
    #[serde(rename = "cacheScope", skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<CacheScope>,
}

impl DiscoverResult {
    /// Return the server software from `_meta`, if the server named it.
    pub fn server_info(&self) -> Option<Implementation> {
        let info = self._meta.as_ref()?.get(META_SERVER_INFO)?;
        serde_json::from_value(info.clone()).ok()
    }
}

/// The description of a server, the same in both eras.
///
/// A server handler returns it from `describe`: the framework answers both
/// `server/discover` and the legacy `initialize` from it. A client builds it
/// from either answer. The framework sets the protocol version and the
/// supported versions; a handler leaves them as they are.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerDescription {
    /// The protocol version in use: the negotiated version of a legacy
    /// connection, or the version of a modern request.
    #[serde(rename = "protocolVersion")]
    pub protocol_version: ProtocolVersion,
    /// The protocol versions that the server supports. A legacy server names
    /// only its negotiated version.
    #[serde(rename = "supportedVersions")]
    pub supported_versions: Vec<ProtocolVersion>,
    /// The capabilities of the server.
    pub capabilities: ServerCapabilities,
    /// The server software, self-reported. A modern server may leave it out.
    #[serde(rename = "serverInfo", skip_serializing_if = "Option::is_none")]
    pub server_info: Option<Implementation>,
    /// Guidance for a model on how to use the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl ServerDescription {
    /// Create the description of a server named `name`, with server version
    /// `0.0.1` and no capabilities.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            protocol_version: ProtocolVersion::V2026_07_28,
            supported_versions: Vec::new(),
            capabilities: ServerCapabilities::default(),
            server_info: Some(Implementation::new(name, "0.0.1")),
            instructions: None,
        }
    }

    /// Build the description of a legacy server from its initialize result.
    pub fn from_initialize(result: InitializeResult) -> Self {
        Self {
            supported_versions: vec![result.protocol_version.clone()],
            protocol_version: result.protocol_version,
            capabilities: result.capabilities,
            server_info: Some(result.server_info),
            instructions: result.instructions,
        }
    }

    /// Build the description of a modern server from its discover result,
    /// with `protocol_version` as the version in use.
    pub fn from_discover(result: &DiscoverResult, protocol_version: ProtocolVersion) -> Self {
        Self {
            protocol_version,
            supported_versions: result.supported_versions.clone(),
            capabilities: result.capabilities.clone(),
            server_info: result.server_info(),
            instructions: result.instructions.clone(),
        }
    }

    /// Return the legacy initialize result of this description, for
    /// `protocol_version`.
    pub fn to_initialize_result(&self, protocol_version: ProtocolVersion) -> InitializeResult {
        let mut result = InitializeResult::new("")
            .with_mcp_version(protocol_version)
            .with_capabilities(self.capabilities.clone());
        if let Some(server_info) = &self.server_info {
            result.server_info = server_info.clone();
        }
        result.instructions = self.instructions.clone();
        result
    }

    /// Return the discover result of this description, naming
    /// `supported_versions`. Cache hints come from the projection.
    pub fn to_discover_result(&self, supported_versions: Vec<ProtocolVersion>) -> DiscoverResult {
        DiscoverResult {
            supported_versions,
            capabilities: self.capabilities.clone(),
            instructions: self.instructions.clone(),
            ttl_ms: None,
            cache_scope: None,
            _meta: None,
            _extra: Default::default(),
        }
    }

    /// Return the era of the protocol version in use.
    pub fn era(&self) -> Era {
        self.protocol_version.era()
    }

    /// Return whether the server declares the extension `id`.
    pub fn supports_extension(&self, id: &str) -> bool {
        self.capabilities.supports_extension(id)
    }

    /// Set the version of the server software (not the MCP version).
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        if let Some(server_info) = &mut self.server_info {
            server_info.version = version.into();
        }
        self
    }

    /// Set the server software.
    pub fn with_server_info(mut self, server_info: Implementation) -> Self {
        self.server_info = Some(server_info);
        self
    }

    /// Set the instructions for a model.
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Set the server capabilities.
    pub fn with_capabilities(mut self, capabilities: ServerCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Enable the logging capability.
    pub fn with_logging(mut self) -> Self {
        self.capabilities.logging = Some(Value::Object(Default::default()));
        self
    }

    /// Enable the prompts capability, with optional list change
    /// notifications.
    pub fn with_prompts(mut self, list_changed: Option<bool>) -> Self {
        self.capabilities = self.capabilities.with_prompts(list_changed);
        self
    }

    /// Enable the resources capability, with optional subscriptions and list
    /// change notifications.
    pub fn with_resources(mut self, subscribe: Option<bool>, list_changed: Option<bool>) -> Self {
        self.capabilities = self.capabilities.with_resources(subscribe, list_changed);
        self
    }

    /// Enable the tools capability, with optional list change notifications.
    pub fn with_tools(mut self, list_changed: Option<bool>) -> Self {
        self.capabilities.tools = Some(ToolsCapability {
            list_changed,
            _extra: Default::default(),
        });
        self
    }

    /// Enable the completions capability.
    pub fn with_completions(mut self) -> Self {
        self.capabilities.completions = Some(Value::Object(Default::default()));
        self
    }

    /// Declare the extension `id` with its settings.
    pub fn with_extension(mut self, id: impl Into<String>, settings: Value) -> Self {
        self.capabilities = self.capabilities.with_extension(id, settings);
        self
    }

    /// Enable the legacy task listing capability.
    pub fn with_tasks_list(mut self) -> Self {
        self.capabilities = self.capabilities.with_tasks_list();
        self
    }

    /// Enable the legacy task cancellation capability.
    pub fn with_tasks_cancel(mut self) -> Self {
        self.capabilities = self.capabilities.with_tasks_cancel();
        self
    }

    /// Enable the legacy task-augmented `tools/call` capability.
    pub fn with_task_tools_call(mut self) -> Self {
        self.capabilities = self.capabilities.with_task_tools_call();
        self
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn discover_result_reads_server_info_from_meta() {
        let result: DiscoverResult = serde_json::from_value(json!({
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}},
            "_meta": {META_SERVER_INFO: {"name": "srv", "version": "2"}},
            "ttlMs": 10,
            "cacheScope": "public"
        }))
        .unwrap();
        let description = ServerDescription::from_discover(&result, ProtocolVersion::V2026_07_28);
        assert_eq!(description.era(), Era::Modern);
        assert_eq!(description.server_info.unwrap().name, "srv");
        assert_eq!(result.ttl_ms, Some(10));
        assert_eq!(result.cache_scope, Some(CacheScope::Public));
    }

    #[test]
    fn description_round_trips_through_initialize() {
        let description = ServerDescription::new("srv")
            .with_version("1.2")
            .with_tools(Some(true))
            .with_instructions("use it");
        let result = description.to_initialize_result(ProtocolVersion::V2025_11_25);
        assert_eq!(result.server_info.name, "srv");
        assert_eq!(result.server_info.version, "1.2");
        let back = ServerDescription::from_initialize(result);
        assert_eq!(back.era(), Era::Legacy);
        assert_eq!(back.instructions.as_deref(), Some("use it"));
        assert!(back.capabilities.tools.is_some());
    }
}
