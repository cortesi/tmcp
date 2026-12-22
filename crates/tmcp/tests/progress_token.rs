//! Integration tests for request progress token propagation.

#![allow(missing_docs)]
#![allow(clippy::tests_outside_test_module)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use tmcp::{
    Result, Server, ServerCtx, ServerHandle, ServerHandler,
    schema::{self},
    testutils::{TestServerContext, WireConnection, make_duplex_pair},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::oneshot,
    time::{Duration, timeout},
};

#[tokio::test]
async fn send_progress_uses_request_token_and_monotonic_counter() {
    let mut test_ctx = TestServerContext::new();
    let ctx = test_ctx
        .ctx()
        .clone()
        .with_progress_token(schema::ProgressToken::String("progress-1".to_owned()));

    ctx.send_progress("first");
    ctx.send_progress("second");

    let first = test_ctx
        .try_recv_notification()
        .await
        .expect("first notification");
    match first {
        schema::ServerNotification::Progress {
            progress_token,
            progress,
            total,
            message,
            _meta: _,
        } => {
            assert!(matches!(
                progress_token,
                schema::ProgressToken::String(token) if token == "progress-1"
            ));
            assert_eq!(progress, 1.0);
            assert_eq!(total, None);
            assert_eq!(message.as_deref(), Some("first"));
        }
        other => panic!("expected progress notification, got {other:?}"),
    }

    let second = test_ctx
        .try_recv_notification()
        .await
        .expect("second notification");
    match second {
        schema::ServerNotification::Progress {
            progress_token,
            progress,
            total,
            message,
            _meta: _,
        } => {
            assert!(matches!(
                progress_token,
                schema::ProgressToken::String(token) if token == "progress-1"
            ));
            assert_eq!(progress, 2.0);
            assert_eq!(total, None);
            assert_eq!(message.as_deref(), Some("second"));
        }
        other => panic!("expected progress notification, got {other:?}"),
    }
}

#[tokio::test]
async fn send_progress_is_noop_without_token() {
    let mut test_ctx = TestServerContext::new();
    test_ctx.ctx().send_progress("ignored");
    assert!(
        test_ctx.try_recv_notification().await.is_none(),
        "progress without token should not enqueue notifications"
    );
}

#[derive(Clone)]
struct ProgressTokenRecorder {
    tx: Arc<Mutex<Option<oneshot::Sender<schema::ProgressToken>>>>,
}

#[async_trait]
impl ServerHandler for ProgressTokenRecorder {
    async fn describe(&self, _ctx: &ServerCtx) -> Result<schema::ServerDescription> {
        Ok(schema::ServerDescription::new("progress-token-server"))
    }

    async fn call_tool(
        &self,
        ctx: &ServerCtx,
        _name: String,
        _arguments: Option<tmcp::Arguments>,
    ) -> Result<schema::CallToolResponse> {
        if let Some(token) = ctx.progress_token()
            && let Some(tx) = self.tx.lock().expect("token recorder lock").take()
        {
            tx.send(token).ok();
        }
        Ok(schema::CallToolResponse::Result(
            schema::CallToolResult::new().with_text_content("ok"),
        ))
    }
}

#[tokio::test]
async fn tools_call_meta_progress_token_reaches_server_context() {
    let (tx_token, rx_token) = oneshot::channel::<schema::ProgressToken>();
    let handler = ProgressTokenRecorder {
        tx: Arc::new(Mutex::new(Some(tx_token))),
    };

    let server = Server::new(move || handler.clone());
    let (server_reader, server_writer, client_reader, mut client_writer) = make_duplex_pair();
    let mut client_reader = BufReader::new(client_reader).lines();

    let server_handle = ServerHandle::from_stream(server, server_reader, server_writer)
        .await
        .expect("start server");

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }
    });
    let init_line = serde_json::to_string(&initialize).expect("serialize init");
    client_writer
        .write_all(init_line.as_bytes())
        .await
        .expect("write init");
    client_writer.write_all(b"\n").await.expect("write newline");
    client_reader
        .next_line()
        .await
        .expect("read init response")
        .expect("init response line");

    let call = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "noop",
            "arguments": {},
            "_meta": {
                "progressToken": "progress-token-42"
            }
        }
    });
    let call_line = serde_json::to_string(&call).expect("serialize call");
    client_writer
        .write_all(call_line.as_bytes())
        .await
        .expect("write call");
    client_writer.write_all(b"\n").await.expect("write newline");

    let observed = timeout(Duration::from_secs(2), rx_token)
        .await
        .expect("timed out waiting for token")
        .expect("token sender dropped");

    match observed {
        schema::ProgressToken::String(token) => assert_eq!(token, "progress-token-42"),
        schema::ProgressToken::Number(value) => {
            panic!("expected string progress token, got numeric token {value}")
        }
    }

    server_handle.stop().await.ok();
}

/// A server that reports progress and the `x/y` metadata of each request.
struct MetaEcho;

impl MetaEcho {
    /// Report progress, and return the text of the `x/y` metadata.
    fn echo(ctx: &ServerCtx) -> String {
        ctx.send_progress("working");
        ctx.request_meta("x/y")
            .map_or_else(|| "none".to_owned(), ToString::to_string)
    }
}

#[async_trait]
impl ServerHandler for MetaEcho {
    async fn describe(&self, _ctx: &ServerCtx) -> Result<schema::ServerDescription> {
        Ok(schema::ServerDescription::new("meta-echo")
            .with_tools()
            .with_resources())
    }

    async fn list_tools(
        &self,
        ctx: &ServerCtx,
        _cursor: Option<schema::Cursor>,
    ) -> Result<schema::ListToolsResult> {
        let tool = schema::Tool::new(Self::echo(ctx), schema::ToolSchema::default());
        Ok(schema::ListToolsResult::new().with_tool(tool))
    }

    async fn read_resource(
        &self,
        ctx: &ServerCtx,
        uri: String,
    ) -> Result<schema::ReadResourceResult> {
        Ok(schema::ReadResourceResult::new()
            .with_content(schema::ResourceContents::text(uri, Self::echo(ctx))))
    }
}

#[tokio::test]
async fn each_method_sees_the_progress_token_and_the_metadata() {
    let mut conn = WireConnection::start(|| MetaEcho).await.expect("start");
    conn.send(&json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "wire", "version": "1"}
        }
    }))
    .await;
    conn.recv().await;
    let modern = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    for (era, extra) in [("legacy", json!({})), ("modern", modern)] {
        for (method, params, value) in [
            (
                "resources/read",
                json!({"uri": "file:///a"}),
                "/result/contents/0/text",
            ),
            ("tools/list", json!({}), "/result/tools/0/name"),
        ] {
            let mut params = params;
            params["_meta"] = extra.clone();
            params["_meta"]["progressToken"] = json!("p");
            params["_meta"]["x/y"] = json!(1);
            conn.send(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
                .await;
            let progress = conn.recv().await;
            assert_eq!(
                progress["params"]["progressToken"], "p",
                "{era} {method}: {progress}"
            );
            let response = conn.recv().await;
            assert_eq!(
                response.pointer(value),
                Some(&json!("1")),
                "{era} {method}: {response}"
            );
        }
    }
}
