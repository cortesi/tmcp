//! Subscriptions: a long-lived `subscriptions/listen` request whose response
//! stream carries the change notifications that the client opted in to.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::META_SUBSCRIPTION_ID;
use crate::schema::RequestId;

/// The notification types of one subscription. Each type is opt-in: the
/// server sends no type that the filter leaves out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionFilter {
    /// Receive `notifications/tools/list_changed`.
    #[serde(rename = "toolsListChanged", skip_serializing_if = "Option::is_none")]
    pub tools_list_changed: Option<bool>,
    /// Receive `notifications/prompts/list_changed`.
    #[serde(rename = "promptsListChanged", skip_serializing_if = "Option::is_none")]
    pub prompts_list_changed: Option<bool>,
    /// Receive `notifications/resources/list_changed`.
    #[serde(
        rename = "resourcesListChanged",
        skip_serializing_if = "Option::is_none"
    )]
    pub resources_list_changed: Option<bool>,
    /// Receive `notifications/resources/updated` for these resource URIs.
    #[serde(
        rename = "resourceSubscriptions",
        skip_serializing_if = "Option::is_none"
    )]
    pub resource_subscriptions: Option<Vec<String>>,
    /// Receive `notifications/tasks` for these task IDs. Tasks extension
    /// only.
    #[serde(rename = "taskIds", skip_serializing_if = "Option::is_none")]
    pub task_ids: Option<Vec<String>>,
    /// The fields of other extensions.
    #[serde(flatten, default, skip_serializing_if = "HashMap::is_empty")]
    pub _extra: HashMap<String, Value>,
}

impl SubscriptionFilter {
    /// Subscribe to the tool list.
    pub fn with_tools_list_changed(mut self) -> Self {
        self.tools_list_changed = Some(true);
        self
    }

    /// Subscribe to the prompt list.
    pub fn with_prompts_list_changed(mut self) -> Self {
        self.prompts_list_changed = Some(true);
        self
    }

    /// Subscribe to the resource list.
    pub fn with_resources_list_changed(mut self) -> Self {
        self.resources_list_changed = Some(true);
        self
    }

    /// Subscribe to the updates of one resource.
    pub fn with_resource(mut self, uri: impl Into<String>) -> Self {
        self.resource_subscriptions
            .get_or_insert_with(Vec::new)
            .push(uri.into());
        self
    }

    /// Subscribe to the status of one task. Tasks extension only.
    pub fn with_task(mut self, task_id: impl Into<String>) -> Self {
        self.task_ids
            .get_or_insert_with(Vec::new)
            .push(task_id.into());
        self
    }

    /// Return whether the filter selects no notification type.
    pub fn is_empty(&self) -> bool {
        self.tools_list_changed != Some(true)
            && self.prompts_list_changed != Some(true)
            && self.resources_list_changed != Some(true)
            && self
                .resource_subscriptions
                .as_ref()
                .is_none_or(Vec::is_empty)
            && self.task_ids.as_ref().is_none_or(Vec::is_empty)
            && self._extra.is_empty()
    }
}

/// Return the `_meta` that ties a notification or the closing result to the
/// subscription opened by the request `id`.
#[doc(hidden)]
pub fn subscription_meta(id: &RequestId) -> Map<String, Value> {
    let id = serde_json::to_value(id).expect("a request ID serializes");
    Map::from_iter([(META_SUBSCRIPTION_ID.to_owned(), id)])
}

/// Return the subscription ID in a notification `_meta`, if present.
#[doc(hidden)]
pub fn subscription_id(meta: Option<&Map<String, Value>>) -> Option<RequestId> {
    let id = meta?.get(META_SUBSCRIPTION_ID)?;
    serde_json::from_value(id.clone()).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn filter_round_trips_with_extension_fields() {
        let wire = json!({
            "toolsListChanged": true,
            "resourceSubscriptions": ["file:///a"],
            "taskIds": ["t1"]
        });
        let filter: SubscriptionFilter = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(filter.tools_list_changed, Some(true));
        assert_eq!(filter.task_ids, Some(vec!["t1".to_owned()]));
        assert_eq!(serde_json::to_value(&filter).unwrap(), wire);
        assert!(SubscriptionFilter::default().is_empty());
    }

    #[test]
    fn subscription_meta_round_trips() {
        let id = RequestId::Number(7);
        let meta = subscription_meta(&id);
        assert_eq!(subscription_id(Some(&meta)), Some(id));
    }
}
