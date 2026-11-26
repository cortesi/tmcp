use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    /// Present if the client supports task-augmented requests. Legacy only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks: Option<ClientTasksCapability>,
    /// The extensions that the client supports, keyed by identifier, each
    /// with its settings. An empty object means support with no settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<BTreeMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

impl ClientCapabilities {
    /// Add an experimental capability
    pub fn with_experimental_capability(mut self, key: impl Into<String>, value: Value) -> Self {
        self.experimental
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), value);
        self
    }

    /// Enable roots capability.
    ///
    /// list_changed indicates whether the client supports notifications for
    /// changes to the roots list.
    pub fn with_roots_capability(mut self, list_changed: bool) -> Self {
        self.roots = Some(RootsCapability {
            list_changed: Some(list_changed),
            _extra: Default::default(),
        });
        self
    }

    /// Enable the roots capability, without list change notifications.
    pub fn with_roots(mut self) -> Self {
        self.roots = Some(RootsCapability {
            list_changed: None,
            _extra: Default::default(),
        });
        self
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
        if caps.roots.is_none() {
            caps.roots.clone_from(&other.roots);
        }
        if caps.sampling.is_none() {
            caps.sampling.clone_from(&other.sampling);
        }
        if let Some(other_elicitation) = &other.elicitation {
            let elicitation = caps
                .elicitation
                .get_or_insert_with(ElicitationCapability::default);
            if elicitation.form.is_none() {
                elicitation.form.clone_from(&other_elicitation.form);
            }
            if elicitation.url.is_none() {
                elicitation.url.clone_from(&other_elicitation.url);
            }
        }
        for (id, settings) in other.extensions.iter().flatten() {
            caps.extensions
                .get_or_insert_with(BTreeMap::new)
                .entry(id.clone())
                .or_insert_with(|| settings.clone());
        }
        caps
    }

    /// Return the capabilities of `required` that this set lacks, or `None`
    /// when it has them all.
    ///
    /// Elicitation counts form mode as declared when the client declares
    /// elicitation without naming a mode, as the spec says.
    pub fn missing(&self, required: &Self) -> Option<Self> {
        let mut missing = Self::default();
        if required.roots.is_some() && self.roots.is_none() {
            missing.roots.clone_from(&required.roots);
        }
        if required.sampling.is_some() && self.sampling.is_none() {
            missing.sampling.clone_from(&required.sampling);
        }
        if let Some(needed) = &required.elicitation {
            let has_url = self
                .elicitation
                .as_ref()
                .is_some_and(|elicitation| elicitation.url.is_some());
            if self.elicitation.is_none() || (needed.url.is_some() && !has_url) {
                missing.elicitation = Some(needed.clone());
            }
        }
        for (id, settings) in required.extensions.iter().flatten() {
            if !self.supports_extension(id) {
                missing = missing.with_extension(id.clone(), settings.clone());
            }
        }
        let none = missing.roots.is_none()
            && missing.sampling.is_none()
            && missing.elicitation.is_none()
            && missing.extensions.is_none();
        (!none).then_some(missing)
    }

    /// Enable sampling capability
    pub fn with_sampling(mut self) -> Self {
        self.sampling = Some(SamplingCapability::default());
        self
    }

    /// Enable elicitation capability.
    pub fn with_elicitation(mut self) -> Self {
        self.elicitation = Some(ElicitationCapability::default());
        self
    }

    /// Enable form-based elicitation capability.
    pub fn with_elicitation_form(mut self) -> Self {
        self.elicitation
            .get_or_insert_with(ElicitationCapability::default)
            .form = Some(HashMap::new());
        self
    }

    /// Enable URL-based elicitation capability.
    pub fn with_elicitation_url(mut self) -> Self {
        self.elicitation
            .get_or_insert_with(ElicitationCapability::default)
            .url = Some(HashMap::new());
        self
    }

    /// Enable task listing capability.
    pub fn with_tasks_list(mut self) -> Self {
        self.tasks
            .get_or_insert_with(ClientTasksCapability::default)
            .list = Some(HashMap::new());
        self
    }

    /// Enable task cancellation capability.
    pub fn with_tasks_cancel(mut self) -> Self {
        self.tasks
            .get_or_insert_with(ClientTasksCapability::default)
            .cancel = Some(HashMap::new());
        self
    }

    /// Enable task-augmented sampling/createMessage capability.
    pub fn with_task_sampling_create_message(mut self) -> Self {
        self.tasks
            .get_or_insert_with(ClientTasksCapability::default)
            .requests
            .get_or_insert_with(ClientTaskRequestsCapability::default)
            .sampling
            .get_or_insert_with(ClientTaskSamplingCapability::default)
            .create_message = Some(HashMap::new());
        self
    }

    /// Enable task-augmented elicitation/create capability.
    pub fn with_task_elicitation_create(mut self) -> Self {
        self.tasks
            .get_or_insert_with(ClientTasksCapability::default)
            .requests
            .get_or_insert_with(ClientTaskRequestsCapability::default)
            .elicitation
            .get_or_insert_with(ClientTaskElicitationCapability::default)
            .create = Some(HashMap::new());
        self
    }
}

/// Capability describing the client's support for filesystem roots.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Present if the server supports task-augmented requests. Legacy only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks: Option<ServerTasksCapability>,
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

    /// Enable experimental capabilities
    pub fn with_experimental(mut self, experimental: HashMap<String, Value>) -> Self {
        self.experimental = Some(experimental);
        self
    }

    /// Enable logging capability
    pub fn with_logging(mut self) -> Self {
        self.logging = Some(Value::Object(serde_json::Map::new()));
        self
    }

    /// Enable completions capability
    pub fn with_completions(mut self) -> Self {
        self.completions = Some(Value::Object(serde_json::Map::new()));
        self
    }

    /// Enable prompts capability with optional list_changed support
    pub fn with_prompts(mut self, list_changed: Option<bool>) -> Self {
        self.prompts = Some(PromptsCapability {
            list_changed,
            _extra: Default::default(),
        });
        self
    }

    /// Enable resources capability with optional subscribe and list_changed
    /// support
    pub fn with_resources(mut self, subscribe: Option<bool>, list_changed: Option<bool>) -> Self {
        self.resources = Some(ResourcesCapability {
            subscribe,
            list_changed,
            _extra: Default::default(),
        });
        self
    }

    /// Enable tools capability with optional list_changed support
    pub fn with_tools(mut self, list_changed: Option<bool>) -> Self {
        self.tools = Some(ToolsCapability {
            list_changed,
            _extra: Default::default(),
        });
        self
    }

    /// Enable task listing capability.
    pub fn with_tasks_list(mut self) -> Self {
        self.tasks
            .get_or_insert_with(ServerTasksCapability::default)
            .list = Some(HashMap::new());
        self
    }

    /// Enable task cancellation capability.
    pub fn with_tasks_cancel(mut self) -> Self {
        self.tasks
            .get_or_insert_with(ServerTasksCapability::default)
            .cancel = Some(HashMap::new());
        self
    }

    /// Enable task-augmented tools/call capability.
    pub fn with_task_tools_call(mut self) -> Self {
        self.tasks
            .get_or_insert_with(ServerTasksCapability::default)
            .requests
            .get_or_insert_with(ServerTaskRequestsCapability::default)
            .tools
            .get_or_insert_with(ServerTaskToolsCapability::default)
            .call = Some(HashMap::new());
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

/// Capability describing the client's support for task-augmented requests.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientTasksCapability {
    /// Present if the client supports tasks/list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<HashMap<String, Value>>,
    /// Present if the client supports tasks/cancel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel: Option<HashMap<String, Value>>,
    /// Request types the client accepts task augmentation for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<ClientTaskRequestsCapability>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Request types the client accepts task augmentation for.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientTaskRequestsCapability {
    /// Task augmentation support for sampling requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling: Option<ClientTaskSamplingCapability>,
    /// Task augmentation support for elicitation requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ClientTaskElicitationCapability>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Task augmentation support for sampling requests.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientTaskSamplingCapability {
    /// Present if sampling/createMessage may be task-augmented.
    #[serde(rename = "createMessage", skip_serializing_if = "Option::is_none")]
    pub create_message: Option<HashMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Task augmentation support for elicitation requests.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientTaskElicitationCapability {
    /// Present if elicitation/create may be task-augmented.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create: Option<HashMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Capability describing the server's support for task-augmented requests.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServerTasksCapability {
    /// Present if the server supports tasks/list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<HashMap<String, Value>>,
    /// Present if the server supports tasks/cancel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel: Option<HashMap<String, Value>>,
    /// Request types the server accepts task augmentation for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<ServerTaskRequestsCapability>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Request types the server accepts task augmentation for.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServerTaskRequestsCapability {
    /// Task augmentation support for tool requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ServerTaskToolsCapability>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Task augmentation support for tool requests.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServerTaskToolsCapability {
    /// Present if tools/call may be task-augmented.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<HashMap<String, Value>>,
    /// Unknown or extension fields preserved from the wire.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

/// Capability describing the server's prompt support.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
            "tasks": {
                "requests": {
                    "sampling": {
                        "createMessage": {},
                        "x-sampling": 42
                    }
                }
            }
        }))
        .expect("capabilities");

        let roots = capabilities.roots.expect("roots capability");
        assert_eq!(roots.list_changed, Some(false));
        assert_eq!(roots._extra["x-roots"], json!(true));

        let tasks = capabilities.tasks.expect("tasks capability");
        let requests = tasks.requests.expect("task requests");
        let sampling = requests.sampling.expect("task sampling");
        assert_eq!(sampling._extra["x-sampling"], json!(42));
    }
}
