//! The start of a connection, and its two directions.

use std::{
    fs,
    path::Path,
    process::{self, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tmcp::{
    Client, ClientCtx, ClientHandler, Error, Result, inspect_client,
    schema::{ClientRequest, EmptyResult, Era, SupportedProtocolVersions},
};
use tokio::{join, process::Command, task::yield_now, time::timeout};

use crate::peer::{PROMPT, connect, connected};

/// A client handler that counts its connections.
struct Counting(Arc<AtomicUsize>);

#[async_trait]
impl ClientHandler for Counting {
    async fn on_connect(&self, _context: &ClientCtx) -> Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[tokio::test]
async fn a_second_init_only_describes_the_server() {
    let connects = Arc::new(AtomicUsize::new(0));
    let client = Client::new("client", "1").with_handler(Counting(Arc::clone(&connects)));
    // The scripted server answers one handshake, so a second one would hang.
    let (mut client, _peer) = connect(client, Era::Legacy, 64 * 1024).await;
    let server = timeout(PROMPT, client.init())
        .await
        .expect("no request")
        .expect("init");
    assert_eq!(server.server_info.expect("server info").name, "scripted");
    assert_eq!(connects.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn inspection_needs_an_initialized_client() {
    let error = inspect_client(&Client::new("client", "1"))
        .await
        .expect_err("no server");
    assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
}

#[tokio::test]
async fn a_modern_client_writes_no_response() {
    let (client, mut peer) = connected(Era::Modern).await;
    peer.send(json!({"jsonrpc": "2.0", "id": 7, "method": "roots/list"}))
        .await;
    peer.send(json!({"jsonrpc": "2.0", "id": 8, "method": 5}))
        .await;
    let (_pending, request) = join!(client.list_tools(None), async {
        let request = peer.recv().await;
        peer.answer(
            &request["id"],
            json!({"resultType": "complete", "tools": [], "ttlMs": 0, "cacheScope": "private"}),
        )
        .await;
        request
    });
    assert_eq!(request["method"], "tools/list", "{request}");
    // Nothing follows: the next message is the next request.
    drop(client);
    let rest = timeout(PROMPT, peer.lines.next_line()).await.expect("EOF");
    assert_eq!(rest.expect("read"), None);
}

#[tokio::test]
async fn large_traffic_in_both_directions_does_not_stop_the_connection() {
    let (client, mut peer) = connect(Client::new("client", "1"), Era::Legacy, 1024).await;
    let large = "x".repeat(1024 * 1024);
    let first = client
        .request::<Value>(ClientRequest::ping())
        .await
        .expect("send");
    let first_id = peer.recv().await["id"].clone();
    let abandoned = client
        .request::<EmptyResult>(ClientRequest::ping())
        .await
        .expect("send");

    // The server reads nothing until the client has read its response, and
    // the client meanwhile has a request and a cancellation to send.
    let request = client.call_tool("large", json!({"data": large}));
    let script = async {
        yield_now().await;
        drop(abandoned);
        peer.answer(&first_id, json!({"data": large})).await;
        assert_eq!(peer.recv().await["method"], "ping");
        let mut call = None;
        let mut cancelled = false;
        while call.is_none() || !cancelled {
            let message = peer.recv().await;
            match message["method"].as_str() {
                Some("tools/call") => call = Some(message["id"].clone()),
                Some("notifications/cancelled") => cancelled = true,
                _ => panic!("unexpected message"),
            }
        }
        peer.answer(&call.expect("a call"), json!({"content": []}))
            .await;
    };
    let (called, first, ()) = timeout(PROMPT, async {
        join!(async { request.await }, first, script)
    })
    .await
    .expect("both directions go on");
    called.expect("call");
    assert_eq!(first.expect("the response")["data"], large);
}

/// Write a server script that serves one legacy connection, and that exits
/// on any other first request. It appends a line to `log` for each start.
#[cfg(unix)]
fn legacy_script(log: &Path) -> Command {
    let response = json!({"jsonrpc": "2.0", "id": "ID", "result": {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "serverInfo": {"name": "old", "version": "1"}
    }})
    .to_string();
    let script = format!(
        "echo start >> '{}'\nread -r request\ncase \"$request\" in\n*'\"initialize\"'*) ;;\n\
         *) exit 1 ;;\nesac\nid=$(printf '%s' \"$request\" | sed 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/')\n\
         printf '%s\\n' '{response}' | sed \"s/ID/$id/\"\nread -r initialized\nread -r end\n",
        log.display()
    );
    let mut command = Command::new("sh");
    command.arg("-c").arg(script);
    command
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_process_that_exits_on_the_probe_starts_again_as_a_legacy_server() {
    let log = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("client-runtime-starts-{}", process::id()));
    fs::remove_file(&log).ok();
    let starts = || fs::read_to_string(&log).expect("the log").lines().count();

    let mut client = Client::new("client", "1");
    let mut server = client
        .connect_process(legacy_script(&log))
        .await
        .expect("the second process connects");
    assert_eq!(server.server.server_info.unwrap().name, "old");
    assert_eq!(client.era(), Some(Era::Legacy));
    assert_eq!(starts(), 2);
    server.process.kill().await.expect("kill");

    // A modern client has no use for a legacy server.
    let mut client =
        Client::new("client", "1").with_protocol_versions(SupportedProtocolVersions::modern_only());
    let error = client
        .connect_process(legacy_script(&log))
        .await
        .map(drop)
        .expect_err("no modern server");
    assert!(matches!(error, Error::ConnectionClosed), "{error:?}");
    assert_eq!(starts(), 3);

    // A child cannot start again, and the error says what can.
    let child = legacy_script(&log)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let error = Client::new("client", "1")
        .connect_child(child)
        .await
        .map(drop)
        .expect_err("the child exits");
    assert!(error.to_string().contains("connect_process"), "{error}");
    assert_eq!(starts(), 4);
    fs::remove_file(&log).expect("remove the log");
}
