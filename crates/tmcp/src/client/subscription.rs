//! The subscriptions of a client.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    future::{Future, poll_fn},
    mem,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
    time::Duration,
};

use futures::Stream;
use serde_json::{Map, Value};

use crate::{
    Error, Result,
    legacy::client::{Follow, FollowedResources},
    request_handler::{PendingRequest, RequestHandler, error_from_response, request_body},
    schema::{
        ClientRequest, JSONRPCResponse, RequestId, ServerNotification, SubscriptionFilter,
        subscription_id,
    },
    server::subscriptions::matches,
};

/// The most changes that wait for the reader of one subscription. Changes of
/// one thing share a place, so only a reader that follows many resources or
/// tasks, and has stopped, reaches the limit.
const MAX_WAITING_CHANGES: usize = 1024;

/// The thing that a change notification reports as stale.
#[derive(Debug, PartialEq, Eq)]
enum Changed {
    /// The tool list.
    Tools,
    /// The prompt list.
    Prompts,
    /// The resource list.
    Resources,
    /// One resource.
    Resource(String),
    /// One task.
    Task(String),
}

impl Changed {
    /// Return what `notification` reports, or `None` for one that is no change
    /// notification.
    fn of(notification: &ServerNotification) -> Option<Self> {
        match notification {
            ServerNotification::ToolListChanged { .. } => Some(Self::Tools),
            ServerNotification::PromptListChanged { .. } => Some(Self::Prompts),
            ServerNotification::ResourceListChanged { .. } => Some(Self::Resources),
            ServerNotification::ResourceUpdated { uri, .. } => Some(Self::Resource(uri.clone())),
            ServerNotification::TaskStatus { params } => Some(Self::Task(params.task_id.clone())),
            _ => None,
        }
    }
}

/// What the connection delivers to one subscription.
#[derive(Default)]
struct Inbox {
    /// Whether the client emulates the subscription on a legacy connection. It
    /// then takes the untagged notifications that the filter selects.
    emulated: bool,
    /// The notification types that the server agreed to send, once known.
    accepted: Option<SubscriptionFilter>,
    /// The changes that wait for the reader, at most one for each thing.
    changes: VecDeque<(Changed, ServerNotification)>,
    /// How the subscription ended: `Ok` when the server closed it.
    end: Option<Result<()>>,
    /// The task that waits for the subscription.
    reader: Option<Waker>,
}

impl Inbox {
    /// Deliver a notification to the subscription, and wake its reader.
    fn deliver(&mut self, notification: &ServerNotification) {
        if self.end.is_some() {
            return;
        }
        if let ServerNotification::SubscriptionsAcknowledged { notifications, .. } = notification {
            self.accepted.get_or_insert_with(|| notifications.clone());
        } else if let Some(changed) = Changed::of(notification) {
            if self.accepted.is_none() {
                self.end = Some(Err(Error::Protocol(
                    "the server sent a change before the acknowledgment of the subscription"
                        .to_owned(),
                )));
            } else if let Some((_, waiting)) =
                self.changes.iter_mut().find(|(other, _)| *other == changed)
            {
                *waiting = notification.clone();
            } else if self.changes.len() == MAX_WAITING_CHANGES {
                self.end = Some(Err(Error::Transport(format!(
                    "the reader of the subscription fell more than {MAX_WAITING_CHANGES} changes \
                     behind"
                ))));
            } else {
                self.changes.push_back((changed, notification.clone()));
            }
        }
        self.wake();
    }

    /// Wake the reader.
    fn wake(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.wake();
        }
    }
}

/// Lock an inbox.
fn lock(inbox: &Mutex<Inbox>) -> MutexGuard<'_, Inbox> {
    inbox.lock().expect("subscription inbox lock")
}

/// The subscriptions of one connection of a client.
#[derive(Default)]
pub struct SubscriptionRegistry {
    /// The inboxes of the open subscriptions.
    inboxes: Mutex<Inboxes>,
    /// The resources that the emulated subscriptions follow.
    pub followed: FollowedResources,
}

/// The inboxes of the open subscriptions.
#[derive(Default)]
struct Inboxes {
    /// Whether the connection has ended.
    closed: bool,
    /// The inboxes, keyed by subscription ID.
    open: HashMap<RequestId, Arc<Mutex<Inbox>>>,
}

impl SubscriptionRegistry {
    /// Lock the inboxes.
    fn inboxes(&self) -> MutexGuard<'_, Inboxes> {
        self.inboxes.lock().expect("subscription registry lock")
    }

    /// Add the subscription `id`. One that the client emulates has its
    /// accepted filter from the start.
    pub fn register(
        self: &Arc<Self>,
        id: RequestId,
        emulated: Option<SubscriptionFilter>,
    ) -> Registration {
        let mut inbox = Inbox {
            emulated: emulated.is_some(),
            accepted: emulated,
            ..Inbox::default()
        };
        let mut inboxes = self.inboxes();
        if inboxes.closed && inbox.emulated {
            inbox.end = Some(Err(Error::ConnectionClosed));
        }
        let inbox = Arc::new(Mutex::new(inbox));
        inboxes.open.insert(id.clone(), Arc::clone(&inbox));
        drop(inboxes);
        Registration {
            registry: Arc::clone(self),
            id,
            inbox,
        }
    }

    /// Deliver a notification from the server: a tagged one to its
    /// subscription, and an untagged one to each emulated subscription whose
    /// filter selects it.
    pub fn deliver(&self, notification: &ServerNotification, meta: Option<&Map<String, Value>>) {
        let inboxes = self.inboxes();
        if let Some(id) = subscription_id(meta) {
            if let Some(inbox) = inboxes.open.get(&id) {
                lock(inbox).deliver(notification);
            }
            return;
        }
        for inbox in inboxes.open.values() {
            let mut inbox = lock(inbox);
            if inbox.emulated
                && inbox
                    .accepted
                    .as_ref()
                    .is_some_and(|filter| matches(filter, notification))
            {
                inbox.deliver(notification);
            }
        }
    }

    /// Return whether an emulated subscription follows the resource `uri`.
    pub fn follows(&self, uri: &str) -> bool {
        self.inboxes().open.values().any(|inbox| {
            let inbox = lock(inbox);
            inbox.emulated
                && inbox
                    .accepted
                    .iter()
                    .flat_map(|filter| filter.resource_subscriptions.iter().flatten())
                    .any(|followed| followed == uri)
        })
    }

    /// Return whether the connection has ended.
    pub fn is_closed(&self) -> bool {
        self.inboxes().closed
    }

    /// End the emulated subscriptions, because the connection ended. Every
    /// other one ends with its request.
    pub fn close(&self) {
        let mut inboxes = self.inboxes();
        inboxes.closed = true;
        for inbox in inboxes.open.values() {
            let mut inbox = lock(inbox);
            if inbox.emulated {
                inbox.end.get_or_insert(Err(Error::ConnectionClosed));
                inbox.wake();
            }
        }
    }
}

/// The place of one subscription in its registry, until it drops.
pub struct Registration {
    /// The registry.
    registry: Arc<SubscriptionRegistry>,
    /// The ID of the subscription.
    id: RequestId,
    /// The inbox of the subscription.
    inbox: Arc<Mutex<Inbox>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.registry.inboxes().open.remove(&self.id);
    }
}

/// An open subscription, from [`Client::listen`](crate::Client::listen).
///
/// It yields the changes that the server reports. A change says that something
/// is stale, so a new change of the same list, resource or task replaces one
/// that still waits for the reader.
///
/// `None` ends the subscription after the server closed it. When the
/// connection or the stream of the subscription is lost, or the reader falls
/// far behind, the last item is an error. The client can then listen again,
/// and must assume that it missed changes.
///
/// ```ignore
/// let mut changes = client.listen(filter).await?;
/// while let Some(change) = changes.next().await {
///     refresh(change?).await;
/// }
/// ```
///
/// Dropping the subscription cancels it at the server.
#[must_use = "dropping a subscription cancels it"]
pub struct Subscription {
    /// The place of the subscription in the client.
    registration: Registration,
    /// The notification types that the server agreed to send.
    accepted: SubscriptionFilter,
    /// The `subscriptions/listen` request; its response ends the
    /// subscription. An emulated or ended subscription has none.
    listen: Option<PendingRequest<JSONRPCResponse>>,
    /// The resources that an emulated subscription follows. Drops after
    /// `registration`, so that it sees which resources are still followed.
    _follow: Option<Follow>,
}

impl fmt::Debug for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.registration.id)
            .field("accepted", &self.accepted)
            .finish_non_exhaustive()
    }
}

impl Subscription {
    /// Return the ID of the subscription: the ID of its
    /// `subscriptions/listen` request.
    pub fn id(&self) -> &RequestId {
        &self.registration.id
    }

    /// Return the notification types that the server agreed to send, which
    /// can be fewer than the client asked for.
    pub fn accepted(&self) -> &SubscriptionFilter {
        &self.accepted
    }

    /// Wait for the next change. See [`Subscription`] for the end.
    pub async fn next(&mut self) -> Option<Result<ServerNotification>> {
        futures::StreamExt::next(self).await
    }

    /// Send `subscriptions/listen`, and wait for the acknowledgment until the
    /// request deadline of the client.
    pub(crate) async fn open(
        requests: &RequestHandler,
        registry: &Arc<SubscriptionRegistry>,
        filter: SubscriptionFilter,
    ) -> Result<Self> {
        let request = requests.prepare_raw(
            request_body(&ClientRequest::subscriptions_listen(filter))?,
            None,
        );
        // Register first: the acknowledgment can arrive during the send.
        let registration = registry.register(request.id().clone(), None);
        let mut subscription = Self {
            registration,
            accepted: SubscriptionFilter::default(),
            listen: Some(request.send().await?),
            _follow: None,
        };
        subscription.accepted =
            poll_fn(|cx| subscription.poll_inbox(cx, |inbox| inbox.accepted.clone()))
                .await
                .unwrap_or_else(|| {
                    Err(Error::Protocol(
                        "the server closed the subscription before its acknowledgment".to_owned(),
                    ))
                })?;
        // The acknowledged request stays open for as long as the subscription.
        subscription.listen = subscription
            .listen
            .take()
            .map(|listen| listen.with_timeout(Duration::ZERO));
        Ok(subscription)
    }

    /// Return a subscription that the client emulates on a legacy connection.
    pub(crate) fn emulated(
        registration: Registration,
        accepted: SubscriptionFilter,
        follow: Follow,
    ) -> Self {
        Self {
            registration,
            accepted,
            listen: None,
            _follow: Some(follow),
        }
    }

    /// Wait until `take` finds something in the inbox, or the subscription
    /// ends: with an error, and then with `None`.
    fn poll_inbox<T>(
        &mut self,
        cx: &mut Context<'_>,
        take: impl Fn(&mut Inbox) -> Option<T>,
    ) -> Poll<Option<Result<T>>> {
        loop {
            {
                let mut inbox = lock(&self.registration.inbox);
                if let Some(found) = take(&mut inbox) {
                    return Poll::Ready(Some(Ok(found)));
                }
                if let Some(end) = &mut inbox.end {
                    // Drops the request, which cancels one that the client
                    // ended.
                    self.listen = None;
                    return Poll::Ready(mem::replace(end, Ok(())).err().map(Err));
                }
                inbox.reader = Some(cx.waker().clone());
            }
            let Some(listen) = &mut self.listen else {
                return Poll::Pending;
            };
            let Poll::Ready(response) = Pin::new(listen).poll(cx) else {
                return Poll::Pending;
            };
            self.listen = None;
            let end = match response {
                Ok(JSONRPCResponse::Error(error)) => {
                    Err(error_from_response("subscriptions/listen", error.error))
                }
                // The server closes a subscription with a result, with a
                // cancellation, or with both.
                Ok(JSONRPCResponse::Result(_)) | Err(Error::Cancelled { .. }) => Ok(()),
                Err(error) => Err(error),
            };
            // Look again: a change can arrive between the look and the
            // response.
            lock(&self.registration.inbox).end.get_or_insert(end);
        }
    }
}

impl Stream for Subscription {
    type Item = Result<ServerNotification>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.poll_inbox(cx, |inbox| {
            inbox.changes.pop_front().map(|(_, change)| change)
        })
    }
}
