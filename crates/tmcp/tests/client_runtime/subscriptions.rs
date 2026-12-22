//! Subscriptions in both eras, and how they end.

use std::time::Duration;

use serde_json::{Value, json};
use tmcp::{
    Client, Error, Subscription,
    schema::{Era, ServerNotification, SubscriptionFilter},
};
use tokio::{io::AsyncWriteExt, join, time::timeout};

use crate::peer::{PROMPT, Peer, connect, connected, ping, tag};

/// A filter of the tool list.
fn tools() -> SubscriptionFilter {
    SubscriptionFilter::default().with_tools_list_changed()
}

/// Open a subscription on a modern connection, and return its ID too.
async fn listen(client: &Client, peer: &mut Peer) -> (Subscription, Value) {
    let (subscription, id) = join!(client.listen(tools()), peer.acknowledge());
    (subscription.expect("listen"), id)
}

/// Wait for the next item of a subscription.
async fn next(subscription: &mut Subscription) -> Option<Result<ServerNotification, Error>> {
    timeout(PROMPT, subscription.next())
        .await
        .expect("the subscription answers")
}

/// Assert that the connection of a subscription was lost, and that the
/// subscription then stays at its end.
async fn assert_lost(mut subscription: Subscription) {
    let last = next(&mut subscription).await;
    assert!(
        matches!(last, Some(Err(Error::ConnectionClosed))),
        "{last:?}"
    );
    assert!(next(&mut subscription).await.is_none());
    assert!(next(&mut subscription).await.is_none());
}

#[tokio::test]
async fn a_lost_connection_ends_a_subscription_with_an_error() {
    let (client, mut peer) = connected(Era::Modern).await;
    let (subscription, _) = listen(&client, &mut peer).await;
    drop(peer);
    assert_lost(subscription).await;

    let (client, peer) = connected(Era::Legacy).await;
    let subscription = client.listen(tools()).await.expect("listen");
    drop(peer);
    assert_lost(subscription).await;
}

#[tokio::test]
async fn dropping_the_client_ends_a_subscription() {
    let (client, mut peer) = connected(Era::Modern).await;
    let (subscription, _) = listen(&client, &mut peer).await;
    drop(client);
    assert_lost(subscription).await;

    let (client, _peer) = connected(Era::Legacy).await;
    let subscription = client.listen(tools()).await.expect("listen");
    drop(client);
    assert_lost(subscription).await;
}

#[tokio::test]
async fn the_server_closes_a_subscription_after_its_last_change() {
    let (client, mut peer) = connected(Era::Modern).await;
    for cancels in [false, true] {
        let (mut subscription, id) = listen(&client, &mut peer).await;
        peer.notify(
            "notifications/tools/list_changed",
            json!({"_meta": tag(&id)}),
        )
        .await;
        if cancels {
            peer.notify("notifications/cancelled", json!({"requestId": id}))
                .await;
        } else {
            peer.answer(&id, json!({"resultType": "complete", "_meta": tag(&id)}))
                .await;
        }
        ping(&client, &mut peer).await;

        let change = next(&mut subscription).await;
        assert!(
            matches!(change, Some(Ok(ServerNotification::ToolListChanged { .. }))),
            "{change:?}"
        );
        assert!(
            next(&mut subscription).await.is_none(),
            "cancels: {cancels}"
        );
        assert!(next(&mut subscription).await.is_none());
    }
}

#[tokio::test]
async fn changes_of_one_thing_share_a_place_in_the_queue() {
    let (client, mut peer) = connected(Era::Legacy).await;
    let mut subscription = client.listen(tools()).await.expect("listen");
    for _ in 0..1000 {
        peer.notify("notifications/tools/list_changed", json!({}))
            .await;
    }
    ping(&client, &mut peer).await;
    drop(peer);
    assert!(matches!(next(&mut subscription).await, Some(Ok(_))));
    assert_lost(subscription).await;
}

#[tokio::test]
async fn a_reader_that_falls_far_behind_loses_its_subscription() {
    let (client, mut peer) = connected(Era::Modern).await;
    let (mut subscription, id) = listen(&client, &mut peer).await;
    for number in 0..=1024 {
        peer.notify(
            "notifications/resources/updated",
            json!({"_meta": tag(&id), "uri": format!("file:///{number}")}),
        )
        .await;
    }
    ping(&client, &mut peer).await;
    for _ in 0..1024 {
        assert!(matches!(next(&mut subscription).await, Some(Ok(_))));
    }
    let lost = next(&mut subscription).await;
    assert!(matches!(lost, Some(Err(Error::Transport(_)))), "{lost:?}");
    assert!(next(&mut subscription).await.is_none());
    // The client no longer wants it, so it tells the server.
    let cancelled = peer.recv().await;
    assert_eq!(cancelled["method"], "notifications/cancelled");
    assert_eq!(cancelled["params"]["requestId"], id);
}

#[tokio::test(start_paused = true)]
async fn an_acknowledgment_has_the_request_deadline_and_the_subscription_has_none() {
    let client = Client::new("client", "1").with_request_timeout(Duration::from_secs(1));
    let (client, mut peer) = connect(client, Era::Modern, 64 * 1024).await;

    let error = timeout(Duration::from_secs(60), client.listen(tools()))
        .await
        .expect("the deadline ends the wait")
        .expect_err("no acknowledgment");
    assert!(matches!(error, Error::Timeout { .. }), "{error:?}");
    let refused = peer.recv().await;
    let cancelled = peer.recv().await;
    assert_eq!(cancelled["params"]["requestId"], refused["id"]);

    let (mut subscription, id) = listen(&client, &mut peer).await;
    let idle = timeout(Duration::from_secs(3600), subscription.next()).await;
    assert!(idle.is_err(), "{idle:?}");
    peer.notify(
        "notifications/tools/list_changed",
        json!({"_meta": tag(&id)}),
    )
    .await;
    assert!(matches!(subscription.next().await, Some(Ok(_))));
}

#[tokio::test]
async fn legacy_subscriptions_share_the_subscription_of_a_resource() {
    let (client, mut peer) = connected(Era::Legacy).await;
    let follow = || SubscriptionFilter::default().with_resource("file:///a");
    // The update comes right behind the response, before the client reads
    // the response.
    let (first, ()) = join!(client.listen(follow()), async {
        let subscribe = peer.recv().await;
        assert_eq!(subscribe["method"], "resources/subscribe");
        let response = json!({"jsonrpc": "2.0", "id": subscribe["id"], "result": {}});
        let update = json!({
            "jsonrpc": "2.0", "method": "notifications/resources/updated",
            "params": {"uri": "file:///a"}
        });
        peer.writer
            .write_all(format!("{response}\n{update}\n").as_bytes())
            .await
            .expect("write");
    });
    let mut first = first.expect("listen");
    assert!(matches!(next(&mut first).await, Some(Ok(_))));

    // The second one needs no request, and it survives the first.
    let mut second = timeout(PROMPT, client.listen(follow()))
        .await
        .expect("no request to wait for")
        .expect("listen");
    drop(first);
    peer.notify(
        "notifications/resources/updated",
        json!({"uri": "file:///a"}),
    )
    .await;
    assert!(matches!(next(&mut second).await, Some(Ok(_))));
    ping(&client, &mut peer).await;

    drop(second);
    let unsubscribe = peer.serve("resources/unsubscribe", json!({})).await;
    assert_eq!(unsubscribe["params"]["uri"], "file:///a");
}

#[tokio::test]
async fn a_refused_resource_leaves_no_legacy_subscription() {
    let (client, mut peer) = connected(Era::Legacy).await;
    let filter = SubscriptionFilter::default()
        .with_resource("file:///a")
        .with_resource("file:///b");
    let (refused, ()) = join!(client.listen(filter), async {
        peer.serve("resources/subscribe", json!({})).await;
        let second = peer.recv().await;
        peer.send(json!({
            "jsonrpc": "2.0", "id": second["id"],
            "error": {"code": -32602, "message": "no such resource"}
        }))
        .await;
    });
    refused.expect_err("the second resource is refused");
    let unsubscribe = peer.serve("resources/unsubscribe", json!({})).await;
    assert_eq!(unsubscribe["params"]["uri"], "file:///a");
}

#[tokio::test]
async fn a_dropped_listen_leaves_the_resource_to_another_one() {
    let (client, mut peer) = connected(Era::Legacy).await;
    let filter = || SubscriptionFilter::default().with_resource("test://a");
    let mut first = Box::pin(client.listen(filter()));
    let mut second = Box::pin(client.listen(filter()));
    let subscribe = tokio::select! {
        biased;
        _ = &mut first => panic!("nobody answered"),
        _ = &mut second => panic!("nobody answered"),
        request = peer.recv() => request,
    };
    assert_eq!(subscribe["method"], "resources/subscribe");
    drop(first);
    // The server sees no cancellation: the second subscription needs the
    // request.
    peer.answer(&subscribe["id"], json!({})).await;
    let mut second = timeout(PROMPT, second)
        .await
        .expect("a prompt answer")
        .expect("listen");
    peer.notify(
        "notifications/resources/updated",
        json!({"uri": "test://a"}),
    )
    .await;
    assert!(matches!(next(&mut second).await, Some(Ok(_))));
    ping(&client, &mut peer).await;
}
