use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::TASKS_EXTENSION;

/// Capabilities a client may support. Known capabilities are defined here,
/// in this schema, but this is not a closed set: any client can define its own,
/// additional capabilities.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientCapabilities {
    /// Experimental, non-standard capabilities that the client supports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental: Option<HashMap<String, Value>>,
    /// Present if the client supports listing roots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roots: Option<RootsCapability>,
    /// Present if the client supports sampling from an LLM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling: Option<SamplingCapability>,
    /// Present if the client supports elicitation from the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ElicitationCapability>,
    /// The extensions that the client supports, keyed by identifier, each
    /// with its settings. An empty object means support with no settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<BTreeMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

impl ClientCapabilities {
    /// Add an experimental capability.
    pub fn with_experimental_capability(mut self, key: impl Into<String>, value: Value) -> Self {
        self.experimental
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), value);
        self
    }

    /// Declare the roots capability.
    pub fn with_roots(mut self) -> Self {
        self.roots.get_or_insert_default();
        self
    }

    /// Declare the Tasks extension.
    pub fn with_tasks(self) -> Self {
        self.with_extension(TASKS_EXTENSION, Value::Object(Map::new()))
    }

    /// Declare the extension `id` with its settings.
    pub fn with_extension(mut self, id: impl Into<String>, settings: Value) -> Self {
        self.extensions
            .get_or_insert_with(BTreeMap::new)
            .insert(id.into(), settings);
        self
    }

    /// Return the settings of the extension `id`, if the client declares it.
    pub fn extension(&self, id: &str) -> Option<&Value> {
        self.extensions.as_ref()?.get(id)
    }

    /// Return whether the client declares the extension `id`.
    pub fn supports_extension(&self, id: &str) -> bool {
        self.extension(id).is_some()
    }

    /// Return the capabilities of both sets: each capability that either
    /// declares.
    pub fn union(&self, other: &Self) -> Self {
        let mut caps = self.clone();
        if other.roots.is_some() {
            caps = caps.with_roots();
        }
        if let Some(sampling) = &other.sampling {
            caps = caps.with_sampling();
            if sampling.tools.is_some() {
                caps = caps.with_sampling_tools();
            }
        }
        if let Some(elicitation) = &other.elicitation {
            // A set that names no mode has form mode only until the URL mode
            // joins it.
            let own = self.elicitation.as_ref();
            if elicitation.supports_form() || own.is_some_and(ElicitationCapability::supports_form)
            {
                caps = caps.with_elicitation();
            }
            if elicitation.url.is_some() {
                caps = caps.with_elicitation_url();
            }
        }
        for (id, settings) in other.extensions.iter().flatten() {
            caps.extensions
                .get_or_insert_default()
                .entry(id.clone())
                .or_insert_with(|| settings.clone());
        }
        caps
    }

    /// Return the capabilities of `required` that this set lacks, or `None`
    /// when it has them all.
    ///
    /// The comparison goes down to the elicitation modes and to tools in
    /// sampling.
    pub fn missing(&self, required: &Self) -> Option<Self> {
        let mut missing = Self::default();
        if required.roots.is_some() && self.roots.is_none() {
            missing = missing.with_roots();
        }
        if let Some(needed) = &required.sampling {
            let tools = |sampling: &SamplingCapability| sampling.tools.is_some();
            if self.sampling.is_none() {
                missing = missing.with_sampling();
            }
            if tools(needed) && !self.sampling.as_ref().is_some_and(tools) {
                missing = missing.with_sampling_tools();
            }
        }
        if let Some(needed) = &required.elicitation {
            let declared = self.elicitation.as_ref();
            if needed.supports_form() && !declared.is_some_and(ElicitationCapability::supports_form)
            {
                missing = missing.with_elicitation();
            }
            if needed.url.is_some() && declared.is_none_or(|declared| declared.url.is_none()) {
                missing = missing.with_elicitation_url();
            }
        }
        for (id, settings) in required.extensions.iter().flatten() {
            if !self.supports_extension(id) {
                missing = missing.with_extension(id.clone(), settings.clone());
            }
        }
        let any = missing.roots.is_some()
            || missing.sampling.is_some()
            || missing.elicitation.is_some()
            || missing.extensions.is_some();
        any.then_some(missing)
    }

    /// Declare the sampling capability.
    pub fn with_sampling(mut self) -> Self {
        self.sampling.get_or_insert_default();
        self
    }

    /// Declare the sampling capability, with tools in sampling requests.
    pub fn with_sampling_tools(mut self) -> Self {
        self.sampling
            .get_or_insert_default()
            .tools
            .get_or_insert_default();
        self
    }

    /// Declare the elicitation capability, in form mode.
    pub fn with_elicitation(mut self) -> Self {
        self.elicitation
            .get_or_insert_default()
            .form
            .get_or_insert_default();
        self
    }

    /// Declare the elicitation capability, in URL mode.
    pub fn with_elicitation_url(mut self) -> Self {
        self.elicitation
            .get_or_insert_default()
            .url
            .get_or_insert_default();
        self
    }
}

/// Capability describing the client's support for filesystem roots.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RootsCapability {
    /// Whether the client supports notifications for changes to the roots list.
    #[serde(rename = "listChanged", skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Capabilities that a server may support. Known capabilities are defined here,
/// in this schema, but this is not a closed set: any server can define its own,
/// additional capabilities.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServerCapabilities {
    /// Experimental, non-standard capabilities that the server supports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental: Option<HashMap<String, Value>>,
    /// Present if the server supports sending log messages to the client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logging: Option<Value>,
    /// Present if the server supports argument autocompletion suggestions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completions: Option<Value>,
    /// Present if the server offers any prompt templates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<PromptsCapability>,
    /// Present if the server offers any resources to read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourcesCapability>,
    /// Present if the server offers any tools to call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsCapability>,
    /// The extensions that the server supports, keyed by identifier, each
    /// with its settings. An empty object means support with no settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<BTreeMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

impl ServerCapabilities {
    /// Declare the extension `id` with its settings.
    pub fn with_extension(mut self, id: impl Into<String>, settings: Value) -> Self {
        self.extensions
            .get_or_insert_with(BTreeMap::new)
            .insert(id.into(), settings);
        self
    }

    /// Return the settings of the extension `id`, if the server declares it.
    pub fn extension(&self, id: &str) -> Option<&Value> {
        self.extensions.as_ref()?.get(id)
    }

    /// Return whether the server declares the extension `id`.
    pub fn supports_extension(&self, id: &str) -> bool {
        self.extension(id).is_some()
    }

    /// Declare the Tasks extension.
    pub fn with_tasks(self) -> Self {
        self.with_extension(TASKS_EXTENSION, Value::Object(Map::new()))
    }

    /// Declare that the server sends log messages.
    pub fn with_logging(mut self) -> Self {
        self.logging = Some(Value::Object(Map::new()));
        self
    }

    /// Declare argument completion.
    pub fn with_completions(mut self) -> Self {
        self.completions = Some(Value::Object(Map::new()));
        self
    }

    /// Declare prompts.
    pub fn with_prompts(mut self) -> Self {
        self.prompts.get_or_insert_default();
        self
    }

    /// Declare prompts, with notifications when the list changes.
    pub fn with_prompts_list_changed(mut self) -> Self {
        self.prompts.get_or_insert_default().list_changed = Some(true);
        self
    }

    /// Declare resources.
    pub fn with_resources(mut self) -> Self {
        self.resources.get_or_insert_default();
        self
    }

    /// Declare resources, with notifications when the list changes.
    pub fn with_resources_list_changed(mut self) -> Self {
        self.resources.get_or_insert_default().list_changed = Some(true);
        self
    }

    /// Declare resources, with subscriptions to the updates of one resource.
    pub fn with_resources_subscribe(mut self) -> Self {
        self.resources.get_or_insert_default().subscribe = Some(true);
        self
    }

    /// Declare tools.
    pub fn with_tools(mut self) -> Self {
        self.tools.get_or_insert_default();
        self
    }

    /// Declare tools, with notifications when the list changes.
    pub fn with_tools_list_changed(mut self) -> Self {
        self.tools.get_or_insert_default().list_changed = Some(true);
        self
    }
}

/// Capability describing the client's support for LLM sampling.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SamplingCapability {
    /// Whether the client supports context inclusion via includeContext
    /// parameter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<HashMap<String, Value>>,
    /// Whether the client supports tool use via tools and toolChoice
    /// parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<HashMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Capability describing the client's support for elicitation.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ElicitationCapability {
    /// Support for form-based elicitation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub form: Option<HashMap<String, Value>>,
    /// Support for URL-based elicitation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<HashMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

impl ElicitationCapability {
    /// Return whether the client supports form mode. A client that names no
    /// mode supports it.
    fn supports_form(&self) -> bool {
        self.form.is_some() || self.url.is_none()
    }
}

/// Capability describing the server's prompt support.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PromptsCapability {
    /// Whether this server supports notifications for changes to the prompt
    /// list.
    #[serde(rename = "listChanged", skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Capability describing the server's resource support.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ResourcesCapability {
    /// Whether this server supports subscribing to resource updates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<bool>,
    /// Whether this server supports notifications for changes to the resource
    /// list.
    #[serde(rename = "listChanged", skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Capability describing the server's tool support.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolsCapability {
    /// Whether this server supports notifications for changes to the tool list.
    #[serde(rename = "listChanged", skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn server_capabilities_preserve_extension_fields() {
        let capabilities: ServerCapabilities = serde_json::from_value(json!({
            "tools": {
                "listChanged": true,
                "x-tools": { "kind": "dynamic" }
            },
            "x-server": { "vendor": "tmcp" }
        }))
        .expect("capabilities");

        let tools = capabilities.tools.expect("tools capability");
        assert_eq!(tools.list_changed, Some(true));
        assert_eq!(tools._extra["x-tools"], json!({ "kind": "dynamic" }));
        assert_eq!(capabilities._extra["x-server"], json!({ "vendor": "tmcp" }));

        let encoded = serde_json::to_value(ServerCapabilities {
            tools: Some(tools),
            ..ServerCapabilities::default()
        })
        .expect("serialize");
        assert_eq!(encoded["tools"]["x-tools"], json!({ "kind": "dynamic" }));
    }

    #[test]
    fn client_capabilities_preserve_nested_extension_fields() {
        let capabilities: ClientCapabilities = serde_json::from_value(json!({
            "roots": {
                "listChanged": false,
                "x-roots": true
            },
            "sampling": {
                "x-sampling": 42
            }
        }))
        .expect("capabilities");

        let roots = capabilities.roots.expect("roots capability");
        assert_eq!(roots.list_changed, Some(false));
        assert_eq!(roots._extra["x-roots"], json!(true));

        let sampling = capabilities.sampling.expect("sampling capability");
        assert_eq!(sampling._extra["x-sampling"], json!(42));
    }

    #[test]
    fn test_client_capabilities_elicitation() {
        let caps = ClientCapabilities::default().with_elicitation();
        let json = serde_json::to_value(&caps).unwrap();
        assert!(json["elicitation"].is_object());
    }

    #[test]
    fn missing_capabilities_go_down_to_modes_and_sampling_tools() {
        let none = ClientCapabilities::default;
        let encoded = |missing: Option<ClientCapabilities>| serde_json::to_value(missing).unwrap();
        let bare: ClientCapabilities = serde_json::from_value(json!({"elicitation": {}})).unwrap();
        assert!(bare.missing(&none().with_elicitation()).is_none());
        for both in [
            bare.union(&none().with_elicitation_url()),
            none().with_elicitation_url().union(&bare),
        ] {
            assert_eq!(
                encoded(Some(both)),
                json!({"elicitation": {"form": {}, "url": {}}})
            );
        }
        assert_eq!(
            encoded(bare.missing(&none().with_elicitation().with_elicitation_url())),
            json!({"elicitation": {"url": {}}})
        );
        assert_eq!(
            encoded(
                none()
                    .with_elicitation_url()
                    .missing(&none().with_elicitation())
            ),
            json!({"elicitation": {"form": {}}})
        );
        assert_eq!(
            encoded(
                none()
                    .with_sampling()
                    .missing(&none().with_sampling_tools())
            ),
            json!({"sampling": {"tools": {}}})
        );
        let all = none()
            .with_roots()
            .union(&bare)
            .union(&none().with_sampling_tools());
        assert!(
            all.missing(&none().with_roots().with_elicitation())
                .is_none()
        );
        assert!(all.missing(&none().with_sampling_tools()).is_none());
    }
}
