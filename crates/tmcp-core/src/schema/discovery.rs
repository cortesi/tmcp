//! Server discovery: the `server/discover` result, cache hints, and the
//! era-neutral description of a server.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Number, Value};

use super::*;
use crate::macros::with_open_meta;

/// Who may cache a cacheable result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheScope {
    /// The result holds no user-specific data, and any cache may share it.
    Public,
    /// The result may be reused only within the same authorization context. An
    /// unknown scope of a peer reads as this one.
    #[serde(other)]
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

/// Decode an optional `ttlMs`. A value that is not a count of milliseconds,
/// such as a negative one, reads as 0: the result is stale at once.
pub(super) fn ttl_ms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let ttl = Option::<Number>::deserialize(deserializer)?;
    Ok(ttl.map(|ttl| ttl.as_u64().unwrap_or(0)))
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
    #[serde(
        rename = "ttlMs",
        default,
        deserialize_with = "ttl_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub ttl_ms: Option<u64>,
    /// Who may cache the result.
    #[serde(rename = "cacheScope", skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<CacheScope>,
}

impl DiscoverResult {
    /// Describe a server that supports `supported_versions`. The projection
    /// adds its software and cache hints.
    pub fn new(
        description: ServerDescription,
        supported_versions: &SupportedProtocolVersions,
    ) -> Self {
        Self {
            supported_versions: supported_versions.as_slice().to_vec(),
            capabilities: description.capabilities,
            instructions: description.instructions,
            ttl_ms: None,
            cache_scope: None,
            _meta: None,
            _extra: Default::default(),
        }
    }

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
/// from either answer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerDescription {
    /// The capabilities of the server.
    pub capabilities: ServerCapabilities,
    /// The server software, self-reported. A modern server may leave it out.
    #[serde(rename = "serverInfo", skip_serializing_if = "Option::is_none")]
    pub server_info: Option<Implementation>,
    /// Guidance for a model on how to use the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl From<DiscoverResult> for ServerDescription {
    fn from(result: DiscoverResult) -> Self {
        Self {
            server_info: result.server_info(),
            capabilities: result.capabilities,
            instructions: result.instructions,
        }
    }
}

impl ServerDescription {
    /// Create the description of a server named `name`, with server version
    /// `0.0.1` and no capabilities.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            server_info: Some(Implementation::new(name, "0.0.1")),
            ..Self::default()
        }
    }

    /// Set the version of the server software (not the MCP version).
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.server_info
            .get_or_insert_with(|| Implementation::new("", ""))
            .version = version.into();
        self
    }

    /// Set the instructions for a model.
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Replace the server capabilities.
    pub fn with_capabilities(mut self, capabilities: ServerCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Declare that the server sends log messages.
    pub fn with_logging(mut self) -> Self {
        self.capabilities = self.capabilities.with_logging();
        self
    }

    /// Declare argument completion.
    pub fn with_completions(mut self) -> Self {
        self.capabilities = self.capabilities.with_completions();
        self
    }

    /// Declare tools.
    pub fn with_tools(mut self) -> Self {
        self.capabilities = self.capabilities.with_tools();
        self
    }

    /// Declare tools, with notifications when the list changes.
    pub fn with_tools_list_changed(mut self) -> Self {
        self.capabilities = self.capabilities.with_tools_list_changed();
        self
    }

    /// Declare prompts.
    pub fn with_prompts(mut self) -> Self {
        self.capabilities = self.capabilities.with_prompts();
        self
    }

    /// Declare prompts, with notifications when the list changes.
    pub fn with_prompts_list_changed(mut self) -> Self {
        self.capabilities = self.capabilities.with_prompts_list_changed();
        self
    }

    /// Declare resources.
    pub fn with_resources(mut self) -> Self {
        self.capabilities = self.capabilities.with_resources();
        self
    }

    /// Declare resources, with notifications when the list changes.
    pub fn with_resources_list_changed(mut self) -> Self {
        self.capabilities = self.capabilities.with_resources_list_changed();
        self
    }

    /// Declare resources, with subscriptions to the updates of one resource.
    pub fn with_resources_subscribe(mut self) -> Self {
        self.capabilities = self.capabilities.with_resources_subscribe();
        self
    }

    /// Declare the Tasks extension.
    pub fn with_tasks(mut self) -> Self {
        self.capabilities = self.capabilities.with_tasks();
        self
    }

    /// Declare the extension `id` with its settings.
    pub fn with_extension(mut self, id: impl Into<String>, settings: Value) -> Self {
        self.capabilities = self.capabilities.with_extension(id, settings);
        self
    }

    /// Return whether the server declares the extension `id`.
    pub fn supports_extension(&self, id: &str) -> bool {
        self.capabilities.supports_extension(id)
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
            "supportedVersions": ["2026-07-28", "DRAFT-2027-v1"],
            "capabilities": {"tools": {}},
            "_meta": {META_SERVER_INFO: {"name": "srv", "version": "2"}},
            "ttlMs": -10,
            "cacheScope": "public"
        }))
        .unwrap();
        assert_eq!(result.ttl_ms, Some(0));
        assert_eq!(result.cache_scope, Some(CacheScope::Public));
        assert_eq!(result.supported_versions.len(), 2);
        let description = ServerDescription::from(result);
        assert_eq!(description.server_info.unwrap().name, "srv");
    }

    #[test]
    fn builders_imply_their_base_capability_in_any_order() {
        let encoded = |description: ServerDescription| {
            serde_json::to_value(description.capabilities).expect("capabilities encode")
        };
        assert_eq!(
            encoded(ServerDescription::new("x").with_tools()),
            json!({"tools": {}})
        );
        assert_eq!(
            encoded(
                ServerDescription::new("x")
                    .with_tools_list_changed()
                    .with_tools()
                    .with_prompts_list_changed()
                    .with_resources_subscribe()
                    .with_resources_list_changed()
                    .with_tasks()
            ),
            json!({
                "tools": {"listChanged": true},
                "prompts": {"listChanged": true},
                "resources": {"subscribe": true, "listChanged": true},
                "extensions": {TASKS_EXTENSION: {}}
            })
        );
    }

    #[test]
    fn with_version_works_without_server_info() {
        let description = ServerDescription::default().with_version("2");
        assert_eq!(description.server_info.unwrap().version, "2");
    }
}
