//! Subscriptions on the server: change notifications on a long-lived
//! `subscriptions/listen` request.
//!
//! The hub of a connection or an endpoint gives each server-wide notification
//! to the subscriptions that asked for its kind. Each subscription has a queue
//! of its own, whose first item is the acknowledgment, and the listen request
//! moves the queue to the client. A change that already waits in the queue is
//! replaced, not queued twice, so a slow client receives the latest state and
//! holds a bounded queue.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::{
    dispatch::{Shared, require_tasks_extension},
    scope::Outlet,
};
use crate::{
    Error, Result, ServerCtx, ServerHandler,
    connection::describe,
    schema::{
        RequestId, ServerCapabilities, ServerNotification, SubscriptionFilter, TASKS_EXTENSION,
        subscription_meta,
    },
    tasks::Follower,
};

/// The most updates of different resources that wait in one queue. Past it, an
/// update names the URI that the client follows.
const MAX_RESOURCE_UPDATES: usize = 256;

/// Return the subset of `requested` that a server with `capabilities`
/// honors. The fields of unknown extensions are not in it.
pub fn accept(
    requested: &SubscriptionFilter,
    capabilities: &ServerCapabilities,
) -> SubscriptionFilter {
    let listed = |requested: Option<bool>, list_changed: Option<bool>| {
        (requested == Some(true) && list_changed == Some(true)).then_some(true)
    };
    let tools = capabilities.tools.as_ref();
    let prompts = capabilities.prompts.as_ref();
    let resources = capabilities.resources.as_ref();
    let subscribe = resources.and_then(|resources| resources.subscribe) == Some(true);
    SubscriptionFilter {
        tools_list_changed: listed(
            requested.tools_list_changed,
            tools.and_then(|tools| tools.list_changed),
        ),
        prompts_list_changed: listed(
            requested.prompts_list_changed,
            prompts.and_then(|prompts| prompts.list_changed),
        ),
        resources_list_changed: listed(
            requested.resources_list_changed,
            resources.and_then(|resources| resources.list_changed),
        ),
        resource_subscriptions: requested
            .resource_subscriptions
            .clone()
            .filter(|uris| subscribe && !uris.is_empty()),
        task_ids: requested
            .task_ids
            .clone()
            .filter(|ids| !ids.is_empty() && capabilities.supports_extension(TASKS_EXTENSION)),
        _extra: HashMap::new(),
    }
}

/// Return whether an update of `uri` reaches a client that follows
/// `followed`: the same resource, or one below it.
pub fn follows(followed: &str, uri: &str) -> bool {
    uri.strip_prefix(followed)
        .is_some_and(|below| below.is_empty() || below.starts_with('/') || followed.ends_with('/'))
}

/// Return whether a subscription with `filter` receives `notification`.
pub fn matches(filter: &SubscriptionFilter, notification: &ServerNotification) -> bool {
    match notification {
        ServerNotification::ToolListChanged { .. } => filter.tools_list_changed == Some(true),
        ServerNotification::PromptListChanged { .. } => filter.prompts_list_changed == Some(true),
        ServerNotification::ResourceListChanged { .. } => {
            filter.resources_list_changed == Some(true)
        }
        ServerNotification::ResourceUpdated { uri, .. } => followed_uri(filter, uri).is_some(),
        ServerNotification::TaskStatus { params } => filter
            .task_ids
            .as_ref()
            .is_some_and(|ids| ids.contains(&params.task_id)),
        _ => false,
    }
}

/// Return the URI of `filter` that follows the resource `uri`.
fn followed_uri<'a>(filter: &'a SubscriptionFilter, uri: &str) -> Option<&'a String> {
    filter
        .resource_subscriptions
        .iter()
        .flatten()
        .find(|followed| follows(followed, uri))
}

/// Return whether `newer` replaces `queued` in a queue: both tell of a change
/// of the same thing.
fn replaces(newer: &ServerNotification, queued: &ServerNotification) -> bool {
    use ServerNotification as N;
    match (newer, queued) {
        (N::ToolListChanged { .. }, N::ToolListChanged { .. })
        | (N::PromptListChanged { .. }, N::PromptListChanged { .. })
        | (N::ResourceListChanged { .. }, N::ResourceListChanged { .. }) => true,
        (N::ResourceUpdated { uri: newer, .. }, N::ResourceUpdated { uri: queued, .. }) => {
            newer == queued
        }
        (N::TaskStatus { params: newer }, N::TaskStatus { params: queued }) => {
            newer.task_id == queued.task_id
        }
        _ => false,
    }
}

/// Return the wire metadata of a notification that a subscription carries.
fn change_meta(notification: &mut ServerNotification) -> Option<&mut Option<Map<String, Value>>> {
    match notification {
        ServerNotification::ToolListChanged { _meta }
        | ServerNotification::PromptListChanged { _meta }
        | ServerNotification::ResourceListChanged { _meta }
        | ServerNotification::ResourceUpdated { _meta, .. } => Some(_meta),
        ServerNotification::TaskStatus { params } => Some(&mut params._meta),
        _ => None,
    }
}

/// The changes that wait for a slow client.
///
/// A newer change replaces a queued one of the same thing, so the queue is
/// bounded.
#[derive(Default)]
pub struct ChangeQueue {
    /// The notifications, in order.
    waiting: Mutex<VecDeque<ServerNotification>>,
    /// Wakes the task that sends them.
    ready: Notify,
}

impl ChangeQueue {
    /// Return whether `notification` tells of a change, and can wait here.
    pub fn takes(notification: &ServerNotification) -> bool {
        replaces(notification, notification)
    }

    /// Queue `notification`. Past [`MAX_RESOURCE_UPDATES`], an update of a
    /// resource names the URI that `followed` returns for it.
    pub fn push(
        &self,
        mut notification: ServerNotification,
        followed: impl FnOnce(&str) -> Option<String>,
    ) {
        let mut waiting = self.waiting.lock().expect("change queue lock");
        if let ServerNotification::ResourceUpdated { uri, .. } = &mut notification
            && waiting.len() >= MAX_RESOURCE_UPDATES
            && let Some(followed) = followed(uri)
        {
            *uri = followed;
        }
        match waiting
            .iter_mut()
            .find(|queued| replaces(&notification, queued))
        {
            Some(queued) => *queued = notification,
            None => waiting.push_back(notification),
        }
        drop(waiting);
        self.ready.notify_one();
    }

    /// Take the next notification, if one waits.
    pub fn pop(&self) -> Option<ServerNotification> {
        self.waiting.lock().expect("change queue lock").pop_front()
    }

    /// Wait for the next notification.
    pub async fn next(&self) -> ServerNotification {
        loop {
            if let Some(notification) = self.pop() {
                return notification;
            }
            self.ready.notified().await;
        }
    }
}

/// One open subscription.
pub struct Entry {
    /// The ID of the listen request, which tags each notification.
    id: RequestId,
    /// The notification types that the server agreed to send.
    filter: SubscriptionFilter,
    /// The notifications that wait for the client.
    queue: ChangeQueue,
}

impl Entry {
    /// Queue `notification`, when the subscription asked for its kind.
    pub fn push(&self, notification: &ServerNotification) {
        if !matches(&self.filter, notification) {
            return;
        }
        let mut notification = notification.clone();
        if let Some(meta) = change_meta(&mut notification) {
            meta.get_or_insert_with(Map::new)
                .extend(subscription_meta(&self.id));
        }
        self.queue
            .push(notification, |uri| followed_uri(&self.filter, uri).cloned());
    }
}

/// The open subscriptions of a connection or an endpoint.
#[derive(Default)]
pub struct SubscriptionHub {
    /// The subscriptions, keyed by a number of the hub: different clients of
    /// an endpoint can use the same request ID.
    entries: Mutex<(u64, HashMap<u64, Arc<Entry>>)>,
}

impl SubscriptionHub {
    /// Open the subscription of the listen request `id` with the accepted
    /// `filter`. Its queue starts with the acknowledgment.
    fn open(&self, id: RequestId, filter: SubscriptionFilter) -> OpenSubscription<'_> {
        let acknowledgment = ServerNotification::SubscriptionsAcknowledged {
            notifications: filter.clone(),
            _meta: Some(subscription_meta(&id)),
        };
        let entry = Arc::new(Entry {
            id,
            filter,
            queue: ChangeQueue::default(),
        });
        entry.queue.push(acknowledgment, |_| None);
        let mut entries = self.entries.lock().expect("subscription hub lock");
        entries.0 += 1;
        let key = entries.0;
        entries.1.insert(key, Arc::clone(&entry));
        OpenSubscription {
            hub: self,
            key,
            entry,
        }
    }

    /// Queue a server-wide notification for each subscription that asked for
    /// its kind.
    pub fn publish(&self, notification: &ServerNotification) {
        let entries = self.entries.lock().expect("subscription hub lock");
        for entry in entries.1.values() {
            entry.push(notification);
        }
    }

    /// Return the resource URIs that the open subscriptions follow.
    pub fn resource_uris(&self) -> Vec<String> {
        let entries = self.entries.lock().expect("subscription hub lock");
        entries
            .1
            .values()
            .flat_map(|entry| entry.filter.resource_subscriptions.iter().flatten())
            .cloned()
            .collect()
    }
}

/// An open subscription. Dropping it closes the subscription.
struct OpenSubscription<'a> {
    /// The hub of the subscription.
    hub: &'a SubscriptionHub,
    /// The key of the subscription in the hub.
    key: u64,
    /// The subscription.
    entry: Arc<Entry>,
}

impl Drop for OpenSubscription<'_> {
    fn drop(&mut self) {
        let mut entries = self.hub.entries.lock().expect("subscription hub lock");
        entries.1.remove(&self.key);
    }
}

/// Serve one `subscriptions/listen` request.
///
/// The subscription takes the types of the filter that the server supports,
/// and stays open until the client cancels it or the server stops. A server
/// that stops ends it with a result that names the subscription.
pub async fn listen<H: ServerHandler + ?Sized>(
    handler: &H,
    ctx: &ServerCtx,
    shared: &Shared,
    requested: &SubscriptionFilter,
) -> Result<Value> {
    let Some(id) = ctx.request_id().cloned().filter(|_| !shared.is_host()) else {
        return Err(Error::InvalidRequest(
            "subscriptions/listen needs a connection".to_owned(),
        ));
    };
    if requested
        .task_ids
        .as_ref()
        .is_some_and(|ids| !ids.is_empty())
    {
        require_tasks_extension(ctx)?;
    }
    let description = describe(handler, ctx).await?;
    let mut accepted = accept(requested, &description.capabilities);
    if let Some(ids) = accepted.task_ids.take() {
        let mut known = Vec::new();
        for id in ids {
            // The client learns nothing about a task that is not its own.
            if handler.get_task(ctx, id.clone()).await.is_ok() {
                known.push(id);
            }
        }
        accepted.task_ids = Some(known).filter(|ids| !ids.is_empty());
    }
    let task_ids = accepted.task_ids.clone();
    let follows_resources = accepted.resource_subscriptions.is_some();
    let subscription = if follows_resources {
        let mut reported = shared.reported.lock().await;
        let subscription = shared.hub.open(id.clone(), accepted);
        shared.report_resources(&mut reported, handler, ctx).await?;
        subscription
    } else {
        shared.hub.open(id.clone(), accepted)
    };
    // The store sends the changes of a task to the subscription for as long as
    // `follower` lives.
    let entry = Arc::clone(&subscription.entry);
    let follower: Follower = Arc::new(move |change| entry.push(change));
    if let (Some(store), Some(ids)) = (handler.tasks(), &task_ids) {
        store.follow(ctx, ids, &follower);
    }
    let outlet = &ctx.scope.outlet;
    let sent = async {
        loop {
            outlet.send(subscription.entry.queue.next().await).await?;
        }
    };
    let ended = tokio::select! {
        biased;
        () = ctx.cancelled() => Err(Error::Cancelled {
            request_id: id.to_string(),
        }),
        () = ctx.connection_closed() => Ok(()),
        ended = sent => ended,
    };
    drop(subscription);
    if follows_resources {
        let mut reported = shared.reported.lock().await;
        shared.report_resources(&mut reported, handler, ctx).await?;
    }
    ended?;
    if matches!(outlet, Outlet::Connection(_)) {
        // On a shared stream, the client learns of the end from this notice.
        let notice = ServerNotification::cancelled(
            Some(id.clone()),
            Some("the server closes the subscription".to_owned()),
        );
        outlet.send(notice).await?;
    }
    Ok(json!({ "_meta": subscription_meta(&id) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> ServerCapabilities {
        ServerCapabilities::default()
            .with_tools_list_changed()
            .with_resources_subscribe()
    }

    fn open(hub: &SubscriptionHub, filter: SubscriptionFilter) -> OpenSubscription<'_> {
        hub.open(RequestId::Number(4), filter)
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
    fn a_followed_uri_covers_the_resources_below_it() {
        assert!(follows("file:///dir", "file:///dir"));
        assert!(follows("file:///dir", "file:///dir/a"));
        assert!(follows("file:///dir/", "file:///dir/a"));
        assert!(!follows("file:///dir", "file:///dirty"));
        assert!(!follows("file:///dir/a", "file:///dir"));
    }

    #[tokio::test]
    async fn the_acknowledgment_comes_first_and_changes_coalesce() {
        let hub = SubscriptionHub::default();
        let change = ServerNotification::tool_list_changed();
        hub.publish(&change);
        let subscription = open(
            &hub,
            SubscriptionFilter::default().with_tools_list_changed(),
        );
        hub.publish(&change);
        hub.publish(&change);
        hub.publish(&ServerNotification::prompt_list_changed());
        assert!(matches!(
            subscription.entry.queue.next().await,
            ServerNotification::SubscriptionsAcknowledged { .. }
        ));
        let ServerNotification::ToolListChanged { _meta } = subscription.entry.queue.next().await
        else {
            panic!("not a list change")
        };
        assert_eq!(_meta, Some(subscription_meta(&RequestId::Number(4))));
        assert!(subscription.entry.queue.pop().is_none());
    }

    #[test]
    fn the_queue_of_a_slow_client_is_bounded() {
        let hub = SubscriptionHub::default();
        let subscription = open(
            &hub,
            SubscriptionFilter::default().with_resource("file:///dir"),
        );
        for number in 0..MAX_RESOURCE_UPDATES * 4 {
            hub.publish(&ServerNotification::resource_updated(format!(
                "file:///dir/{number}"
            )));
        }
        let queue = subscription.entry.queue.waiting.lock().unwrap();
        assert_eq!(queue.len(), MAX_RESOURCE_UPDATES + 1);
        assert!(matches!(
            queue.back(),
            Some(ServerNotification::ResourceUpdated { uri, .. }) if uri == "file:///dir"
        ));
    }

    #[test]
    fn a_dropped_subscription_leaves_the_hub() {
        let hub = SubscriptionHub::default();
        let first = open(&hub, SubscriptionFilter::default().with_resource("a:b"));
        let second = open(&hub, SubscriptionFilter::default().with_resource("a:c"));
        drop(first);
        assert_eq!(hub.resource_uris(), ["a:c"]);
        drop(second);
        assert!(hub.resource_uris().is_empty());
    }
}
