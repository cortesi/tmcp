//! Multi round-trip requests: the server asks for client input in a result,
//! and the client retries the request with the answers.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, de::DeserializeOwned, ser};
use serde_json::{Map, Value};

use super::*;
use crate::macros::with_open_meta;

/// One request for client input inside an input-required result.
#[derive(Debug, Clone)]
pub enum InputRequest {
    /// Ask the user for input (`elicitation/create`).
    Elicit(Box<ElicitRequestParams>),
    /// Ask the client to sample a model (`sampling/createMessage`).
    CreateMessage(Box<CreateMessageParams>),
    /// Ask for the client's roots (`roots/list`), with optional `_meta`.
    ListRoots(Option<Map<String, Value>>),
}

impl InputRequest {
    /// Return the method of the request.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Elicit(_) => "elicitation/create",
            Self::CreateMessage(_) => "sampling/createMessage",
            Self::ListRoots(_) => "roots/list",
        }
    }

    /// Return the client capabilities that the request needs.
    pub fn required_capabilities(&self) -> ClientCapabilities {
        match self {
            Self::Elicit(params) => match params.as_ref() {
                ElicitRequestParams::Url(_) => ClientCapabilities::default().with_elicitation_url(),
                ElicitRequestParams::Form(_) => ClientCapabilities::default().with_elicitation(),
            },
            Self::CreateMessage(_) => ClientCapabilities::default().with_sampling(),
            Self::ListRoots(_) => ClientCapabilities::default().with_roots(),
        }
    }
}

impl Serialize for InputRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let params = match self {
            Self::Elicit(params) => serde_json::to_value(params),
            Self::CreateMessage(params) => serde_json::to_value(params),
            Self::ListRoots(meta) => Ok(meta.as_ref().map_or(Value::Null, |meta| {
                Value::Object(Map::from_iter([(
                    "_meta".to_owned(),
                    Value::Object(meta.clone()),
                )]))
            })),
        }
        .map_err(ser::Error::custom)?;
        let mut object = Map::new();
        object.insert("method".to_owned(), Value::from(self.method()));
        if !params.is_null() {
            object.insert("params".to_owned(), params);
        }
        object.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InputRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The wire shape of an input request.
        #[derive(Deserialize)]
        struct Wire {
            /// The method of the request.
            method: String,
            /// The params of the request.
            #[serde(default)]
            params: Option<Value>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let params = wire.params.unwrap_or(Value::Object(Map::new()));
        match wire.method.as_str() {
            "elicitation/create" => serde_json::from_value(params)
                .map(|params| Self::Elicit(Box::new(params)))
                .map_err(de::Error::custom),
            "sampling/createMessage" => serde_json::from_value(params)
                .map(|params| Self::CreateMessage(Box::new(params)))
                .map_err(de::Error::custom),
            "roots/list" => Ok(Self::ListRoots(
                params.get("_meta").and_then(Value::as_object).cloned(),
            )),
            other => Err(de::Error::custom(format!(
                "unknown input request method `{other}`"
            ))),
        }
    }
}

/// The requests for client input of one result, keyed by server-assigned IDs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InputRequests(pub BTreeMap<String, InputRequest>);

impl InputRequests {
    /// Add one request under `key`.
    pub fn insert(&mut self, key: impl Into<String>, request: InputRequest) {
        self.0.insert(key.into(), request);
    }

    /// Return whether the map has no requests.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Return the requests in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &InputRequest)> {
        self.0.iter()
    }
}

/// The client's answers to the requests of an input-required result, keyed
/// as the requests were.
///
/// An answer does not name its kind, so the getters decode it as the kind
/// that the server asked for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InputResponses(pub BTreeMap<String, Value>);

impl InputResponses {
    /// Add one answer under `key`.
    ///
    /// # Errors
    ///
    /// Returns an error if `response` cannot be serialized.
    pub fn insert(
        &mut self,
        key: impl Into<String>,
        response: &impl Serialize,
    ) -> serde_json::Result<()> {
        self.0.insert(key.into(), serde_json::to_value(response)?);
        Ok(())
    }

    /// Decode the answer under `key` as `T`, or return `None` without one.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<serde_json::Result<T>> {
        self.0
            .get(key)
            .map(|value| serde_json::from_value(value.clone()))
    }

    /// Decode the answer under `key` as an elicitation result.
    pub fn elicit(&self, key: &str) -> Option<serde_json::Result<ElicitResult>> {
        self.get(key)
    }

    /// Decode the answer under `key` as a sampling result.
    pub fn create_message(&self, key: &str) -> Option<serde_json::Result<CreateMessageResult>> {
        self.get(key)
    }

    /// Decode the answer under `key` as a roots result.
    pub fn list_roots(&self, key: &str) -> Option<serde_json::Result<ListRootsResult>> {
        self.get(key)
    }

    /// Return whether the map has an answer under `key`.
    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Return whether the map has no answers.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// An interim result: the server needs client input before it can finish the
/// request. The client fulfils the requests and retries the original request
/// with the answers and the exact request state.
#[with_open_meta]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputRequiredResult {
    /// Always `input_required`.
    #[serde(rename = "resultType", default = "input_required")]
    pub result_type: ResultType,
    /// The requests that the client must fulfil before the retry.
    #[serde(rename = "inputRequests", skip_serializing_if = "Option::is_none")]
    pub input_requests: Option<InputRequests>,
    /// Opaque state that the client echoes on the retry.
    #[serde(rename = "requestState", skip_serializing_if = "Option::is_none")]
    pub request_state: Option<String>,
}

/// The result type of an input-required result.
fn input_required() -> ResultType {
    ResultType::InputRequired
}

impl InputRequiredResult {
    /// Create an input-required result with requests and request state.
    pub fn new(input_requests: Option<InputRequests>, request_state: Option<String>) -> Self {
        Self {
            result_type: ResultType::InputRequired,
            input_requests,
            request_state,
            _meta: None,
            _extra: Default::default(),
        }
    }

    /// Ask the user for input under `key`.
    pub fn with_elicit(mut self, key: impl Into<String>, params: ElicitRequestParams) -> Self {
        self.input_requests
            .get_or_insert_with(InputRequests::default)
            .insert(key, InputRequest::Elicit(Box::new(params)));
        self
    }

    /// Ask the client to sample a model under `key`.
    pub fn with_create_message(
        mut self,
        key: impl Into<String>,
        params: CreateMessageParams,
    ) -> Self {
        self.input_requests
            .get_or_insert_with(InputRequests::default)
            .insert(key, InputRequest::CreateMessage(Box::new(params)));
        self
    }

    /// Ask for the client's roots under `key`.
    pub fn with_list_roots(mut self, key: impl Into<String>) -> Self {
        self.input_requests
            .get_or_insert_with(InputRequests::default)
            .insert(key, InputRequest::ListRoots(None));
        self
    }

    /// Set the opaque state that the client echoes on the retry.
    pub fn with_state(mut self, state: impl Into<String>) -> Self {
        self.request_state = Some(state.into());
        self
    }

    /// Return the client capabilities that the requests need together.
    pub fn required_capabilities(&self) -> ClientCapabilities {
        self.input_requests
            .iter()
            .flat_map(InputRequests::iter)
            .fold(ClientCapabilities::default(), |caps, (_, request)| {
                caps.union(&request.required_capabilities())
            })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn input_requests_round_trip_by_method() {
        let wire = json!({
            "ask": {
                "method": "elicitation/create",
                "params": {
                    "message": "name?",
                    "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}
                }
            },
            "roots": {"method": "roots/list"}
        });
        let requests: InputRequests = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(requests.0["ask"], InputRequest::Elicit(_)));
        assert!(matches!(requests.0["roots"], InputRequest::ListRoots(None)));
        assert_eq!(serde_json::to_value(&requests).unwrap(), wire);
    }

    #[test]
    fn input_required_result_carries_its_type() {
        let result = InputRequiredResult::new(None, Some("state".to_owned()));
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({"resultType": "input_required", "requestState": "state"})
        );
    }

    #[test]
    fn responses_decode_by_the_kind_asked_for() {
        let responses: InputResponses = serde_json::from_value(json!({
            "ask": {"action": "accept", "content": {"name": "octocat"}}
        }))
        .unwrap();
        let result = responses.elicit("ask").unwrap().unwrap();
        assert!(matches!(result.action, ElicitAction::Accept));
        assert!(responses.elicit("missing").is_none());
    }
}
