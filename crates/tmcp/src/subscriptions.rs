//! Subscriptions of a client: change notifications on a long-lived
//! `subscriptions/listen` request.
//!
//! A modern server tags each notification with its subscription, and sends the
//! acknowledgment that opens the subscription first. A legacy connection has
//! no subscriptions: the client emulates one from the notifications of the
//! connection.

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
    request_handler::{Pending, RequestHandler, error_from_response},
    schema::{
        ClientRequest, EmptyResult, JSONRPCResponse, RequestId, ServerNotification,
        SubscriptionFilter, subscription_id,
    },
    server::subscriptions::matches,
};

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
