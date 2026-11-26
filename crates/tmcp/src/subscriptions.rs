//! Subscriptions: change notifications on a long-lived `subscriptions/listen`
//! request.
//!
//! A modern server sends list changes and resource updates only to the
//! subscriptions that asked for them, each tagged with its subscription ID,
//! and only after the acknowledgment that opens the subscription. A legacy
//! connection has no subscriptions: the client emulates one from the
//! notifications of the connection.

use std::{
    collections::HashMap,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

use futures::Stream;
use serde_json::{Map, Value};
use tokio::{runtime::Handle, sync::mpsc};

use crate::{
    Result,
    jsonrpc::create_jsonrpc_notification,
    request_handler::{Pending, RequestHandler, error_from_response},
    schema::{
        ClientRequest, EmptyResult, JSONRPCMessage, JSONRPCResponse, RequestId, ServerCapabilities,
        ServerNotification, SubscriptionFilter, TASKS_EXTENSION, subscription_id,
        subscription_meta,
    },
};

/// Return the subset of `requested` that a server with `capabilities`
/// honors.
pub fn accept(
    requested: &SubscriptionFilter,
    capabilities: &ServerCapabilities,
) -> SubscriptionFilter {
    let listed = |requested: Option<bool>, list_changed: Option<bool>| {
        (requested == Some(true) && list_changed == Some(true)).then_some(true)
    };
    let subscribe = capabilities
        .resources
        .as_ref()
        .and_then(|resources| resources.subscribe)
        == Some(true);
    SubscriptionFilter {
        tools_list_changed: listed(
            requested.tools_list_changed,
            capabilities
                .tools
                .as_ref()
                .and_then(|tools| tools.list_changed),
        ),
        prompts_list_changed: listed(
            requested.prompts_list_changed,
            capabilities
                .prompts
                .as_ref()
                .and_then(|prompts| prompts.list_changed),
        ),
        resources_list_changed: listed(
            requested.resources_list_changed,
            capabilities
                .resources
                .as_ref()
                .and_then(|resources| resources.list_changed),
        ),
        resource_subscriptions: requested
            .resource_subscriptions
            .clone()
            .filter(|uris| subscribe && !uris.is_empty()),
        task_ids: requested
            .task_ids
            .clone()
            .filter(|ids| !ids.is_empty() && capabilities.supports_extension(TASKS_EXTENSION)),
        _extra: requested._extra.clone(),
    }
}

/// Return whether a subscription with `filter` receives `notification`.
pub fn matches(filter: &SubscriptionFilter, notification: &ServerNotification) -> bool {
    match notification {
        ServerNotification::ToolListChanged { .. } => filter.tools_list_changed == Some(true),
        ServerNotification::PromptListChanged { .. } => filter.prompts_list_changed == Some(true),
        ServerNotification::ResourceListChanged { .. } => {
            filter.resources_list_changed == Some(true)
        }
        ServerNotification::ResourceUpdated { uri, .. } => filter
            .resource_subscriptions
            .as_ref()
            .is_some_and(|uris| uris.iter().any(|subscribed| subscribed == uri)),
        ServerNotification::TaskStatus { params } => filter
            .task_ids
            .as_ref()
            .is_some_and(|ids| ids.contains(&params.task.task_id)),
        _ => false,
    }
}

/// Return `notification` with the subscription ID `id` in its `_meta`.
fn tagged(notification: &ServerNotification, id: &RequestId) -> ServerNotification {
    let mut notification = notification.clone();
    let meta = match &mut notification {
        ServerNotification::ToolListChanged { _meta }
        | ServerNotification::PromptListChanged { _meta }
        | ServerNotification::ResourceListChanged { _meta }
        | ServerNotification::ResourceUpdated { _meta, .. } => _meta,
        ServerNotification::TaskStatus { params } => &mut params._meta,
        _ => return notification,
    };
    meta.get_or_insert_with(Map::new)
        .extend(subscription_meta(id));
    notification
}

/// One subscription of a server connection.
struct Entry {
    /// The notification types that the server agreed to send.
    filter: SubscriptionFilter,
    /// Whether the acknowledgment has gone out; no notification goes before
    /// it.
    acknowledged: bool,
    /// The stream of a subscription that has its own, such as the response
    /// stream of an HTTP request; `None` on a stream transport, whose
    /// connection carries the notifications.
    sink: Option<mpsc::UnboundedSender<ServerNotification>>,
}

/// The stream of one subscription, for a transport whose requests each have
/// their own response stream.
///
/// A transport puts it into the extensions of a `subscriptions/listen`
/// request; the change notifications of the subscription then go to it. A
/// hook for the HTTP transport of `tmcp-http`. Not a stable API.
#[doc(hidden)]
#[derive(Clone)]
pub struct SubscriptionSink(pub mpsc::UnboundedSender<ServerNotification>);

/// The open subscriptions of a server connection.
#[derive(Default)]
pub struct SubscriptionHub {
    /// The subscriptions, keyed by the ID of their `subscriptions/listen`
    /// request.
    entries: Mutex<HashMap<RequestId, Entry>>,
}

impl SubscriptionHub {
    /// Open the subscription `id` with the accepted `filter`, delivered to
    /// `sink` or to the connection. It receives no notification before its
    /// acknowledgment goes out.
    pub fn open(
        &self,
        id: RequestId,
        filter: SubscriptionFilter,
        sink: Option<mpsc::UnboundedSender<ServerNotification>>,
    ) {
        self.entries.lock().expect("subscription hub lock").insert(
            id,
            Entry {
                filter,
                acknowledged: false,
                sink,
            },
        );
    }

    /// Close the subscription `id`.
    pub fn close(&self, id: &RequestId) {
        self.entries
            .lock()
            .expect("subscription hub lock")
            .remove(id);
    }

    /// Return the resource URIs that the open subscriptions follow.
    pub fn resource_uris(&self) -> Vec<String> {
        let entries = self.entries.lock().expect("subscription hub lock");
        let mut uris: Vec<String> = entries
            .values()
            .flat_map(|entry| entry.filter.resource_subscriptions.iter().flatten())
            .cloned()
            .collect();
        uris.sort();
        uris.dedup();
        uris
    }

    /// Route a notification to the open subscriptions, and return the copies
    /// for the connection: the acknowledgment of one subscription, or a
    /// change notification tagged for each acknowledged subscription that
    /// asked for it. A subscription with its own sink receives its copy
    /// there.
    pub fn route(&self, notification: &ServerNotification) -> Vec<ServerNotification> {
        let mut entries = self.entries.lock().expect("subscription hub lock");
        if let ServerNotification::SubscriptionsAcknowledged { _meta, .. } = notification {
            return match subscription_id(_meta.as_ref())
                .and_then(|id| entries.get_mut(&id).map(|entry| (id, entry)))
            {
                Some((_, entry)) => {
                    entry.acknowledged = true;
                    vec![notification.clone()]
                }
                None => Vec::new(),
            };
        }
        let mut copies = Vec::new();
        for (id, entry) in entries.iter() {
            if !entry.acknowledged || !matches(&entry.filter, notification) {
                continue;
            }
            let copy = tagged(notification, id);
            match &entry.sink {
                Some(sink) => drop(sink.send(copy)),
                None => copies.push(copy),
            }
        }
        copies
    }
}

/// The delivery of one subscription in a client.
struct Delivery {
    /// The filter of a subscription that the client emulates on a legacy
    /// connection; `None` for a modern subscription, which the server tags.
    legacy_filter: Option<SubscriptionFilter>,
    /// Where its notifications go.
    sender: mpsc::UnboundedSender<ServerNotification>,
}

/// The subscriptions of a client, keyed by subscription ID.
#[derive(Default)]
pub struct SubscriptionRegistry {
    /// The deliveries, keyed by subscription ID.
    deliveries: Mutex<HashMap<RequestId, Delivery>>,
    /// The number of the next emulated subscription.
    next_legacy: AtomicU64,
}

impl SubscriptionRegistry {
    /// Return the ID of a new emulated subscription on a legacy connection.
    pub fn next_legacy_id(&self) -> RequestId {
        let number = self.next_legacy.fetch_add(1, Ordering::Relaxed);
        RequestId::String(format!("legacy-subscription-{number}"))
    }

    /// Add the delivery of a subscription.
    fn insert(
        &self,
        id: RequestId,
        legacy_filter: Option<SubscriptionFilter>,
        sender: mpsc::UnboundedSender<ServerNotification>,
    ) {
        self.deliveries
            .lock()
            .expect("subscription registry lock")
            .insert(
                id,
                Delivery {
                    legacy_filter,
                    sender,
                },
            );
    }

    /// Remove the delivery of a subscription.
    fn remove(&self, id: &RequestId) {
        self.deliveries
            .lock()
            .expect("subscription registry lock")
            .remove(id);
    }

    /// Deliver a notification from the server to its subscriptions: a tagged
    /// one to its subscription, and an untagged change notification to each
    /// emulated subscription whose filter selects it.
    pub fn deliver(&self, notification: &ServerNotification, meta: Option<&Map<String, Value>>) {
        let deliveries = self.deliveries.lock().expect("subscription registry lock");
        if let Some(id) = subscription_id(meta) {
            if let Some(delivery) = deliveries.get(&id) {
                drop(delivery.sender.send(notification.clone()));
            }
            return;
        }
        for delivery in deliveries.values() {
            if delivery
                .legacy_filter
                .as_ref()
                .is_some_and(|filter| matches(filter, notification))
            {
                drop(delivery.sender.send(notification.clone()));
            }
        }
    }
}

/// An open subscription of a client, from
/// [`Client::listen`](crate::Client::listen).
///
/// It yields the change notifications that the server agreed to send, and
/// ends when the server closes the subscription or the connection ends.
/// Dropping it ends the subscription: a modern client cancels its
/// `subscriptions/listen` request, and an emulated legacy subscription stops
/// following its resources.
pub struct Subscription {
    /// The ID of the subscription.
    id: RequestId,
    /// The notification types that the server agreed to send.
    accepted: SubscriptionFilter,
    /// The notifications of the subscription.
    notifications: mpsc::UnboundedReceiver<ServerNotification>,
    /// The `subscriptions/listen` request of a modern subscription; its
    /// response ends the subscription.
    listen: Option<Pending<JSONRPCResponse>>,
    /// The registry that delivers the notifications.
    registry: Arc<SubscriptionRegistry>,
    /// The resources that an emulated legacy subscription follows, with the
    /// requests that stop following them.
    legacy_resources: Option<(Vec<String>, RequestHandler)>,
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.id)
            .field("accepted", &self.accepted)
            .field("modern", &self.listen.is_some())
            .finish_non_exhaustive()
    }
}

impl Subscription {
    /// Return the ID of the subscription: the ID of its
    /// `subscriptions/listen` request.
    pub fn id(&self) -> &RequestId {
        &self.id
    }

    /// Return the notification types that the server agreed to send.
    pub fn accepted(&self) -> &SubscriptionFilter {
        &self.accepted
    }

    /// Wait for the next notification, or `None` when the subscription ends.
    pub async fn next(&mut self) -> Option<ServerNotification> {
        futures::StreamExt::next(self).await
    }

    /// Open a modern subscription: send `subscriptions/listen`, and wait for
    /// the acknowledgment.
    pub(crate) async fn open_modern(
        requests: &RequestHandler,
        registry: Arc<SubscriptionRegistry>,
        filter: SubscriptionFilter,
    ) -> Result<Self> {
        let (sender, mut notifications) = mpsc::unbounded_channel();
        let request = ClientRequest::subscriptions_listen(filter);
        let (id, mut listen) = requests
            .request_open(&request, |id| {
                registry.insert(id.clone(), None, sender);
            })
            .await?;
        let accepted = tokio::select! {
            first = notifications.recv() => match first {
                Some(ServerNotification::SubscriptionsAcknowledged { notifications, .. }) => {
                    notifications
                }
                other => {
                    registry.remove(&id);
                    return Err(crate::Error::Protocol(format!(
                        "a subscription opened with {other:?}, not its acknowledgment"
                    )));
                }
            },
            response = &mut listen => {
                registry.remove(&id);
                return Err(match response {
                    Ok(JSONRPCResponse::Error(error)) => {
                        error_from_response("subscriptions/listen", error.error)
                    }
                    Ok(JSONRPCResponse::Result(_)) => crate::Error::Protocol(
                        "the server closed the subscription before its acknowledgment".to_owned(),
                    ),
                    Err(error) => error,
                });
            }
        };
        Ok(Self {
            id,
            accepted,
            notifications,
            listen: Some(listen),
            registry,
            legacy_resources: None,
        })
    }

    /// Open an emulated subscription on a legacy connection, which follows
    /// `filter` among the notifications of the connection.
    pub(crate) fn open_legacy(
        id: RequestId,
        registry: Arc<SubscriptionRegistry>,
        accepted: SubscriptionFilter,
        requests: RequestHandler,
    ) -> Self {
        let (sender, notifications) = mpsc::unbounded_channel();
        registry.insert(id.clone(), Some(accepted.clone()), sender);
        let resources = accepted.resource_subscriptions.clone().unwrap_or_default();
        Self {
            id,
            accepted,
            notifications,
            listen: None,
            registry,
            legacy_resources: Some((resources, requests)),
        }
    }
}

impl Stream for Subscription {
    type Item = ServerNotification;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Poll::Ready(item) = self.notifications.poll_recv(cx) {
            return Poll::Ready(item);
        }
        if let Some(listen) = &mut self.listen
            && Pin::new(listen).poll(cx).is_ready()
        {
            // The server ended the subscription, or the connection ended.
            self.listen = None;
            return Poll::Ready(None);
        }
        Poll::Pending
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.registry.remove(&self.id);
        if let Some((resources, requests)) = self.legacy_resources.take()
            && !resources.is_empty()
            && let Ok(runtime) = Handle::try_current()
        {
            runtime.spawn(async move {
                for uri in resources {
                    let result: Result<EmptyResult> =
                        requests.request(ClientRequest::unsubscribe(uri)).await;
                    if let Err(error) = result {
                        tracing::debug!("Failed to stop following a resource: {error}");
                    }
                }
            });
        }
    }
}

/// Return the wire message of a server notification. A hook for the HTTP
/// transport of `tmcp-http`. Not a stable API.
#[doc(hidden)]
pub fn notification_message(notification: &ServerNotification) -> JSONRPCMessage {
    JSONRPCMessage::Notification(create_jsonrpc_notification(notification))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> ServerCapabilities {
        ServerCapabilities::default()
            .with_tools(Some(true))
            .with_resources(Some(true), None)
    }

    #[test]
    fn the_server_accepts_what_it_supports() {
        let requested = SubscriptionFilter::default()
            .with_tools_list_changed()
            .with_prompts_list_changed()
            .with_resource("file:///a");
        let accepted = accept(&requested, &caps());
        assert_eq!(accepted.tools_list_changed, Some(true));
        assert_eq!(accepted.prompts_list_changed, None);
        assert_eq!(
            accepted.resource_subscriptions,
            Some(vec!["file:///a".to_owned()])
        );
    }

    #[test]
    fn nothing_goes_before_the_acknowledgment() {
        let hub = SubscriptionHub::default();
        let id = RequestId::Number(4);
        hub.open(
            id.clone(),
            SubscriptionFilter::default().with_tools_list_changed(),
            None,
        );
        let change = ServerNotification::tool_list_changed();
        assert!(hub.route(&change).is_empty());
        let ack = ServerNotification::SubscriptionsAcknowledged {
            notifications: SubscriptionFilter::default(),
            _meta: Some(subscription_meta(&id)),
        };
        assert_eq!(hub.route(&ack).len(), 1);
        let routed = hub.route(&change);
        assert_eq!(routed.len(), 1);
        let ServerNotification::ToolListChanged { _meta } = &routed[0] else {
            panic!("not a list change")
        };
        assert_eq!(subscription_id(_meta.as_ref()), Some(id));
        assert!(
            hub.route(&ServerNotification::prompt_list_changed())
                .is_empty()
        );
    }
}
