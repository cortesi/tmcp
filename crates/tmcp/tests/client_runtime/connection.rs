//! The start of a connection, and its two directions.

use std::{
    fs,
    io::{self, Read},
    path::Path,
    process::{self, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tmcp::{
    Client, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx, ServerHandler,
    inspect_client,
    schema::{
        ClientRequest, ElicitRequestParams, ElicitResult, EmptyResult, Era, ListRootsResult,
        ServerDescription, SupportedProtocolVersions,
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex},
    join,
    process::Command,
    task::{spawn_blocking, yield_now},
    time::{Instant, sleep, timeout},
};

use crate::peer::{PROMPT, connect, connected, ping};

/// A client handler that counts its connections.
struct Counting(Arc<AtomicUsize>);

#[async_trait]
impl ClientHandler for Counting {
    async fn on_connect(&self, _context: &ClientCtx) -> Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// A client handler that counts the connections that ended.
struct Ended(Arc<AtomicUsize>);

#[async_trait]
impl ClientHandler for Ended {
    async fn on_shutdown(&self, _context: &ClientCtx) -> Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// A client handler whose answers do not fit in a frame.
struct Oversized;

#[async_trait]
impl ClientHandler for Oversized {
    async fn list_roots(&self, _context: &ClientCtx) -> Result<ListRootsResult> {
        let uri = "x".repeat(65 * 1024 * 1024);
        Ok(serde_json::from_value(json!({"roots": [{"uri": uri}]}))?)
    }

    async fn elicit(
        &self,
        _context: &ClientCtx,
        _params: ElicitRequestParams,
    ) -> Result<ElicitResult> {
        Err(Error::InternalError("x".repeat(65 * 1024 * 1024)))
    }
}

/// A server that refuses every client.
struct Closed;

#[async_trait]
impl ServerHandler for Closed {
    async fn on_connect(&self, _context: &ServerCtx, _remote: &str) -> Result<()> {
        Err(Error::InvalidParams("closed on Sundays".to_owned()))
    }

    async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
        Ok(ServerDescription::new("closed"))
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
async fn a_client_response_over_the_frame_limit_becomes_an_error() {
    let client = Client::new("client", "1").with_handler(Oversized);
    let (client, mut peer) = connect(client, Era::Legacy, 64 * 1024).await;
    let form = json!({"message": "?", "requestedSchema": {"type": "object", "properties": {}}});
    for (id, method, params) in [
        (1, "roots/list", json!({})),
        (2, "elicitation/create", form),
    ] {
        peer.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let refused = peer.recv().await;
        assert_eq!(refused["id"], id, "{refused}");
        assert_eq!(refused["error"]["code"], -32603, "{refused}");
    }
    ping(&client, &mut peer).await;
}

#[tokio::test]
async fn large_traffic_in_both_directions_does_not_stop_the_connection() {
    let (client, mut peer) = connect(Client::new("client", "1"), Era::Legacy, 1024).await;
    let large = "x".repeat(1024 * 1024);
    let first = client
        .request::<Value>(ClientRequest::ping(), None)
        .await
        .expect("send");
    let first_id = peer.recv().await["id"].clone();
    let abandoned = client
        .request::<EmptyResult>(ClientRequest::ping(), None)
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

#[tokio::test]
async fn a_client_learns_why_the_server_refuses_it() {
    for versions in [
        SupportedProtocolVersions::default(),
        SupportedProtocolVersions::modern_only(),
        SupportedProtocolVersions::legacy_only(),
    ] {
        let (server_reader, client_writer) = duplex(64 * 1024);
        let (client_reader, server_writer) = duplex(64 * 1024);
        tokio::spawn(Server::new(|| Closed).serve_stream(server_reader, server_writer));
        let error = Client::new("client", "1")
            .with_protocol_versions(versions)
            .connect_stream(client_reader, client_writer)
            .await
            .expect_err("the server refuses");
        assert!(
            matches!(&error, Error::InvalidParams(reason) if reason.contains("closed on Sundays")),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn the_shutdown_callback_runs_however_the_connection_ends() {
    let ends = Arc::new(AtomicUsize::new(0));
    let client = || Client::new("client", "1").with_handler(Ended(Arc::clone(&ends)));
    let (mut client_1, _peer) = connect(client(), Era::Modern, 64 * 1024).await;
    client_1.disconnect().await;
    assert_eq!(ends.load(Ordering::Relaxed), 1);
    client_1.disconnect().await;
    assert_eq!(ends.load(Ordering::Relaxed), 1);

    let (client_2, mut peer) = connect(client(), Era::Modern, 64 * 1024).await;
    drop(client_2);
    let end = timeout(PROMPT, peer.lines.next_line()).await.expect("EOF");
    assert_eq!(end.expect("read"), None);
    timeout(PROMPT, async {
        while ends.load(Ordering::Relaxed) < 2 {
            yield_now().await;
        }
    })
    .await
    .expect("the callback runs");
}

#[tokio::test]
async fn a_blocked_send_ends_with_its_connection() {
    let client = Client::new("client", "1").without_request_timeout();
    let (client, mut peer) = connect(client, Era::Modern, 1024).await;
    let call = client.call_tool("large", json!({"data": "x".repeat(64 * 1024)}));
    let (result, ()) = timeout(PROMPT, async {
        join!(async { call.await }, async {
            yield_now().await;
            // The server leaves, and does not read what is on the way.
            peer.writer.shutdown().await.expect("shutdown");
        })
    })
    .await
    .expect("the call ends");
    assert!(matches!(result, Err(Error::ConnectionClosed)), "{result:?}");
}

/// Serve a modern-only server that starts after `delay`.
fn slow_modern_server(delay: Duration, reader: DuplexStream, mut writer: DuplexStream) {
    tokio::spawn(async move {
        sleep(delay).await;
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: Value = serde_json::from_str(&line).expect("a message");
            let mut response = match message["method"].as_str() {
                Some("server/discover") => json!({"result": {
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {}
                }}),
                Some("initialize") => json!({"error": {
                    "code": -32022, "message": "unsupported",
                    "data": {"supported": ["2026-07-28"], "requested": "2025-11-25"}
                }}),
                _ => continue,
            };
            response["jsonrpc"] = json!("2.0");
            response["id"] = message["id"].clone();
            let line = format!("{response}\n");
            writer.write_all(line.as_bytes()).await.expect("write");
        }
    });
}

#[tokio::test(start_paused = true)]
async fn a_modern_server_that_misses_the_probe_connects_in_the_modern_era() {
    let (server_reader, client_writer) = duplex(64 * 1024);
    let (client_reader, server_writer) = duplex(64 * 1024);
    slow_modern_server(Duration::from_secs(15), server_reader, server_writer);
    let mut client = Client::new("client", "1");
    client
        .connect_stream(client_reader, client_writer)
        .await
        .expect("connect");
    assert_eq!(client.era(), Some(Era::Modern));
}

#[tokio::test(start_paused = true)]
async fn the_discovery_timeout_can_exceed_the_request_timeout() {
    let (server_reader, client_writer) = duplex(64 * 1024);
    let (client_reader, server_writer) = duplex(64 * 1024);
    slow_modern_server(Duration::from_secs(50), server_reader, server_writer);
    let mut client = Client::new("client", "1")
        .with_request_timeout(Duration::from_secs(5))
        .with_discovery_timeout(Duration::from_secs(60));
    client
        .connect_stream(client_reader, client_writer)
        .await
        .expect("connect");
    assert_eq!(client.era(), Some(Era::Modern));
}

/// Return the command that runs `script`, after a line that reads the first
/// request into `$request` and its ID into `$id`.
#[cfg(unix)]
fn answering_script(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.arg("-c").arg(format!(
        "read -r request\nid=$(printf '%s' \"$request\" | sed 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/')\n{script}"
    ));
    command
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_process_that_refuses_the_probe_and_exits_starts_again() {
    let refusal = json!({"jsonrpc": "2.0", "id": "ID",
        "error": {"code": -32600, "message": "not initialized"}});
    let response = json!({"jsonrpc": "2.0", "id": "ID", "result": {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "serverInfo": {"name": "old", "version": "1"}
    }});
    let script = format!(
        "case \"$request\" in\n*'\"initialize\"'*) ;;\n\
         *) printf '%s\\n' '{refusal}' | sed \"s/ID/$id/\"; exit 1 ;;\nesac\n\
         printf '%s\\n' '{response}' | sed \"s/ID/$id/\"\nread -r initialized\nread -r end\n"
    );
    let mut client = Client::new("client", "1");
    let connect = client.connect_process(answering_script(&script));
    let mut server = timeout(PROMPT, connect)
        .await
        .expect("a prompt connection")
        .expect("the second process connects");
    assert_eq!(client.era(), Some(Era::Legacy));
    server.process.kill().await.expect("kill");
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_process_has_the_request_timeout_for_the_probe() {
    // The server says nothing, so the virtual time jumps to each deadline.
    let start = Instant::now();
    let mut client = Client::new("client", "1").with_request_timeout(Duration::from_secs(300));
    client
        .connect_process(answering_script("read -r end\n"))
        .await
        .map(drop)
        .expect_err("no answer");
    assert!(start.elapsed() >= Duration::from_secs(300));
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn the_probe_of_a_process_ends_without_a_request_timeout() {
    let response = json!({"jsonrpc": "2.0", "id": "ID", "result": {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "serverInfo": {"name": "old", "version": "1"}
    }});
    // The server ignores each message before `initialize`.
    let command = answering_script(&format!(
        "while true; do\ncase \"$request\" in\n*'\"initialize\"'*) break ;;\nesac\n\
         read -r request\ndone\n\
         id=$(printf '%s' \"$request\" | sed 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/')\n\
         printf '%s\\n' '{response}' | sed \"s/ID/$id/\"\nread -r initialized\nread -r end\n"
    ));
    let mut client = Client::new("client", "1").without_request_timeout();
    let mut server = client.connect_process(command).await.expect("connect");
    assert_eq!(client.era(), Some(Era::Legacy));
    server.process.kill().await.expect("kill");
}

#[cfg(unix)]
#[tokio::test]
async fn a_cancelled_connect_kills_its_process() {
    // The process holds the pipe open for as long as it lives.
    let (mut alive, held) = io::pipe().expect("a pipe");
    let child = Command::new("sleep")
        .arg("20")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(held)
        .spawn()
        .expect("spawn");
    let mut client = Client::new("client", "1");
    timeout(Duration::from_millis(100), client.connect_child(child))
        .await
        .map(drop)
        .expect_err("the server says nothing");
    let end = spawn_blocking(move || alive.read_to_end(&mut Vec::new()));
    timeout(PROMPT, end)
        .await
        .expect("the process ends")
        .expect("join")
        .expect("read");
}
