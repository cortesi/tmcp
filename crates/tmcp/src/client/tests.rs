//! Unit tests of the client.

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
};

use tokio::{
    io::duplex,
    process::Command,
    sync::{Mutex, oneshot},
    time::{Duration, sleep, timeout},
};

use super::*;

#[test]
fn test_pagination_api() {
    // This test just verifies the API is ergonomic - it doesn't run async
    // code
    let client = Client::new("test-client", "1.0.0");

    // These should all compile cleanly
    drop(async {
        // Simple calls without cursors - passing None
        client.list_tools(None).await.unwrap();
        client.list_resources(None).await.unwrap();
        client.list_prompts(None).await.unwrap();
        client.list_resource_templates(None).await.unwrap();

        // Calls with cursor as Cursor type
        let cursor = Cursor::from("cursor");
        client.list_tools(cursor.clone()).await.unwrap();
        client.list_resources(cursor.clone()).await.unwrap();
        client.list_prompts(cursor.clone()).await.unwrap();
        client.list_resource_templates(cursor).await.unwrap();

        // Calls with explicit Some(Cursor)
        client
            .list_tools(Some(Cursor::from("some_cursor")))
            .await
            .unwrap();
        client
            .list_resources(Some(Cursor::from("some_cursor")))
            .await
            .unwrap();
        client
            .list_prompts(Some(Cursor::from("some_cursor")))
            .await
            .unwrap();
        client
            .list_resource_templates(Some(Cursor::from("some_cursor")))
            .await
            .unwrap();
    });
}

#[test]
fn test_call_tool_api() {
    // Define struct for testing Serialize arguments
    #[derive(serde::Serialize)]
    struct MyParams {
        key: String,
    }

    // This test just verifies the API is ergonomic - it doesn't run async
    // code
    let client = Client::new("test-client", "1.0.0");

    // These should all compile cleanly
    drop(async {
        // Call without arguments - pass () which serializes to empty object
        client.call_tool("my_tool", ()).await.unwrap();

        // Call with String for tool name
        let tool_name = "another_tool".to_string();
        client.call_tool(tool_name, ()).await.unwrap();

        // Call with &String
        let tool_name = "third_tool".to_string();
        client.call_tool(&tool_name, ()).await.unwrap();

        // Call with HashMap arguments directly (implements Serialize)
        let mut args = HashMap::new();
        args.insert("param".to_string(), serde_json::json!("value"));
        client.call_tool("tool_with_args", args).await.unwrap();

        // Call with a struct that implements Serialize
        let params = MyParams {
            key: "value".to_string(),
        };
        client.call_tool("tool_with_struct", params).await.unwrap();
    });
}

use crate::{
    connection::{ClientHandler as ClientHandlerTrait, ServerHandler as ServerHandlerTrait},
    context::{ClientCtx as ClientCtxType, ServerCtx},
    schema::{ClientNotification, ServerNotification},
    server::{Server, ServerHandle},
    transport::{GenericDuplex, StreamTransport, TestTransport},
};

async fn setup_client_server() -> (Client, ServerHandle) {
    // Create a minimal test connection
    #[derive(Debug, Default)]
    struct TestConnection;

    #[async_trait::async_trait]
    impl ServerHandlerTrait for TestConnection {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("test-server").with_version("1.0.0"))
        }
    }

    let (client_transport, server_transport) = TestTransport::create_pair();

    let server = Server::new(TestConnection::default);
    let server_handle = ServerHandle::from_transport(server, server_transport)
        .await
        .expect("Failed to start server");

    let mut client = Client::new("test-client", "1.0.0")
        .with_protocol_versions(SupportedProtocolVersions::legacy_only());
    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");

    client.init().await.expect("Failed to initialize");

    (client, server_handle)
}

// Test that a ClientHandler implementation receives notifications sent
// by the server.
#[tokio::test]
async fn test_client_receives_server_notification() {
    // Custom client connection that records notifications
    struct NotifClientHandler {
        tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    }

    #[async_trait::async_trait]
    impl ClientHandlerTrait for NotifClientHandler {
        async fn notification(
            &self,
            _context: &ClientCtxType,
            notification: ServerNotification,
        ) -> Result<()> {
            if matches!(
                notification,
                ServerNotification::ToolListChanged { _meta: _ }
            ) {
                let mut tx_guard = self.tx.lock().await;
                if let Some(tx) = tx_guard.take() {
                    tx.send(()).ok();
                }
            }
            Ok(())
        }
    }

    // Server handler that advertises tools capability (with list_changed)
    #[derive(Debug, Default)]
    struct DummyServerHandler;

    #[async_trait::async_trait]
    impl ServerHandlerTrait for DummyServerHandler {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            // Return capabilities that include tools with list_changed
            Ok(ServerDescription::new("test-server")
                .with_version("1.0.0")
                .with_tools_list_changed())
        }
    }

    // Channel to signal when notification is received
    let (tx_notif, rx_notif) = oneshot::channel::<()>();

    // Create transport pair
    let (client_transport, server_transport) = TestTransport::create_pair();

    // Start server - capabilities come from handler's initialize response
    let server = Server::new(DummyServerHandler::default);
    let server_handle = ServerHandle::from_transport(server, server_transport)
        .await
        .expect("Failed to start server");

    // Create client with notif handler
    let mut client = Client::new("test-client", "1.0.0")
        .with_protocol_versions(SupportedProtocolVersions::legacy_only())
        .with_handler(NotifClientHandler {
            tx: Arc::new(Mutex::new(Some(tx_notif))),
        });

    // Connect and initialize
    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");

    client.init().await.expect("Failed to initialize");

    // Send server notification
    server_handle.send_server_notification(&ServerNotification::tool_list_changed());

    // Wait for notification to be received
    timeout(Duration::from_secs(1), rx_notif)
        .await
        .expect("Notification not received")
        .expect("Receiver dropped");
}

/// Ensure notifications are not forwarded when the server lacks the
/// corresponding capability.
#[tokio::test(start_paused = true)]
async fn test_server_notification_filtered_without_capability() {
    struct NotifClientHandler {
        tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    }

    #[async_trait::async_trait]
    impl ClientHandlerTrait for NotifClientHandler {
        async fn notification(
            &self,
            _context: &ClientCtxType,
            _notification: ServerNotification,
        ) -> Result<()> {
            let mut tx_guard = self.tx.lock().await;
            if let Some(tx) = tx_guard.take() {
                tx.send(()).ok();
            }
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct DummyServerHandler;

    #[async_trait::async_trait]
    impl ServerHandlerTrait for DummyServerHandler {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("test-server"))
        }
    }

    let (tx_notif, rx_notif) = oneshot::channel::<()>();

    let (client_transport, server_transport) = TestTransport::create_pair();

    // Start server without tools capability
    let server = Server::new(DummyServerHandler::default);
    let server_handle = ServerHandle::from_transport(server, server_transport)
        .await
        .expect("Failed to start server");

    let mut client = Client::new("test-client", "1.0.0")
        .with_protocol_versions(SupportedProtocolVersions::legacy_only())
        .with_handler(NotifClientHandler {
            tx: Arc::new(Mutex::new(Some(tx_notif))),
        });

    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");

    client.init().await.expect("Failed to initialize");

    server_handle.send_server_notification(&ServerNotification::tool_list_changed());

    let res = timeout(Duration::from_millis(200), rx_notif).await;
    assert!(res.is_err(), "Notification should be filtered");
}

// Test that a ServerHandler implementation receives notifications sent
// by the client.
#[tokio::test]
async fn test_server_receives_client_notification() {
    // Server connection that records notification
    #[derive(Debug, Default)]
    struct NotifyServerHandler {
        tx: Arc<StdMutex<Option<oneshot::Sender<()>>>>,
    }

    #[async_trait::async_trait]
    impl ServerHandlerTrait for NotifyServerHandler {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("test-server").with_version("1.0.0"))
        }

        async fn notification(
            &self,
            _context: &ServerCtx,
            notification: ClientNotification,
        ) -> Result<()> {
            if matches!(notification, ClientNotification::Initialized { _meta: _ }) {
                let maybe_tx = self.tx.lock().unwrap().take();
                if let Some(tx) = maybe_tx {
                    tx.send(()).ok();
                }
            }
            Ok(())
        }
    }

    // Client connection that sends a notification on connect
    #[derive(Clone)]
    struct NotifyClientHandler;

    #[async_trait::async_trait]
    impl ClientHandlerTrait for NotifyClientHandler {
        async fn on_connect(&self, context: &ClientCtxType) -> Result<()> {
            context.notify(ClientNotification::initialized())?;
            Ok(())
        }
    }

    // Channel to notify when server receives notification
    let (tx_notif, rx_notif) = oneshot::channel();

    // Create transport pair
    let (client_transport, server_transport) = TestTransport::create_pair();

    let shared_tx: Arc<StdMutex<Option<oneshot::Sender<()>>>> =
        Arc::new(StdMutex::new(Some(tx_notif)));

    // Start server with notif connection
    let server = {
        let tx_clone = shared_tx.clone();
        Server::new(move || NotifyServerHandler {
            tx: tx_clone.clone(),
        })
    };
    let server_handle = ServerHandle::from_transport(server, server_transport)
        .await
        .expect("Failed to start server");

    // Create client with notifier connection
    let mut client = Client::new("test-client", "1.0.0")
        .with_protocol_versions(SupportedProtocolVersions::legacy_only())
        .with_handler(NotifyClientHandler);

    // Connect and initialize
    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");

    client.init().await.expect("Failed to initialize");

    // Wait for server to receive notification
    timeout(Duration::from_secs(1), rx_notif)
        .await
        .expect("Server did not receive notification")
        .expect("Receiver dropped");
    drop(server_handle);
}

#[tokio::test]
async fn test_client_ping_server() {
    let (client, _server) = setup_client_server().await;
    client.ping().await.expect("Ping failed");
}

#[tokio::test]
async fn test_connect_stream() {
    // Create a minimal test connection
    #[derive(Debug, Default)]
    struct TestStreamHandler;

    #[async_trait::async_trait]
    impl ServerHandlerTrait for TestStreamHandler {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("test-server")
                .with_version("1.0.0")
                .with_tools_list_changed())
        }
    }

    // Create a pair of duplex streams for testing
    let (client_reader, server_writer) = duplex(8192);
    let (server_reader, client_writer) = duplex(8192);

    // Create server - capabilities come from handler's initialize response
    let server = Server::new(TestStreamHandler::default);

    // Create server transport from the streams
    let server_duplex = GenericDuplex::new(server_reader, server_writer);
    let server_transport = Box::new(StreamTransport::new(server_duplex));

    let _server_handle = ServerHandle::from_transport(server, server_transport)
        .await
        .expect("Failed to start server");

    // Create and connect client using connect_stream
    let mut client = Client::new("test-client", "1.0.0");
    let result = client
        .connect_stream(client_reader, client_writer)
        .await
        .expect("Failed to connect client");

    assert_eq!(result.server_info.as_ref().unwrap().name, "test-server");

    // Test that we can ping
    client.ping().await.expect("Ping failed");
}

#[tokio::test]
async fn test_connect_process() {
    // This test would require an actual MCP server binary to spawn
    // For now, we'll just test that the API compiles and handles errors
    // correctly

    let mut client = Client::new("test-client", "1.0.0");

    // Try to spawn a non-existent process
    let cmd = Command::new("non-existent-mcp-server");
    let result = client.connect_process(cmd).await;

    // Should fail with a transport error
    assert!(result.is_err());
    if let Err(Error::Transport(msg)) = result {
        assert!(msg.contains("Failed to spawn process"));
    } else {
        panic!("Expected Transport error");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn connect_child_initializes_pre_spawned_process() {
    let response = r#"{"jsonrpc":"2.0","id":"req-1","result":{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"child-server","version":"1.0.0"}}}"#;
    let script = format!("read _request; printf '%s\\n' '{response}'; read _initialized; sleep 30");
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = command.spawn().expect("spawn child fixture");
    let mut client = Client::new("test-client", "1.0.0")
        .with_protocol_versions(SupportedProtocolVersions::legacy_only());

    let mut server = client
        .connect_child(child)
        .await
        .expect("connect pre-spawned child");

    assert_eq!(
        server.server.server_info.as_ref().unwrap().name,
        "child-server"
    );
    server.process.kill().await.expect("kill child fixture");
}

#[cfg(unix)]
#[tokio::test]
async fn connect_child_rejects_missing_pipes() {
    let child = Command::new("sh")
        .args(["-c", "sleep 30"])
        .spawn()
        .expect("spawn child without pipes");
    let mut client = Client::new("test-client", "1.0.0");

    let error = match client.connect_child(child).await {
        Ok(_) => panic!("missing pipes must fail"),
        Err(error) => error,
    };

    assert!(matches!(error, Error::Transport(message) if message.contains("stdin")));
}

#[tokio::test]
async fn test_reconnect_works() {
    // Create a minimal test connection
    #[derive(Debug, Default)]
    struct TestConnection;

    #[async_trait::async_trait]
    impl ServerHandlerTrait for TestConnection {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("test-server").with_version("1.0.0"))
        }
    }

    // Test that we can connect multiple times (e.g., after disconnect)
    let (mut client, server1) = setup_client_server().await;

    // First connection is already established by setup_client_server
    client.ping().await.expect("First ping failed");

    server1.stop().await.expect("stop the first server");

    // Now create a new server and reconnect
    let (client_transport, server_transport) = TestTransport::create_pair();

    // Create a new test server
    let server = Server::new(TestConnection::default);
    let _server2 = ServerHandle::from_transport(server, server_transport)
        .await
        .expect("Failed to start second server");

    // Reconnect the client
    client
        .connect(client_transport)
        .await
        .expect("Reconnect failed");

    // Initialize and test the new connection
    client.init().await.expect("Re-initialize failed");
    client.ping().await.expect("Ping after reconnect failed");
}

#[tokio::test(start_paused = true)]
async fn a_modern_only_probe_times_out_as_a_request() {
    // Without a legacy fallback, a silent server is a timeout, not a
    // legacy server.
    let (client_transport, _server_transport) = TestTransport::create_pair();
    let mut client = Client::new("test", "1.0")
        .with_protocol_versions(SupportedProtocolVersions::modern_only())
        .with_request_timeout(Duration::from_millis(100));
    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");
    let result = client.init().await;
    assert!(matches!(result, Err(Error::Timeout { .. })), "{result:?}");
}

#[tokio::test]
async fn test_request_timeout() {
    let (client_transport, _server_transport) = TestTransport::create_pair();

    let mut client = Client::new("test", "1.0").with_request_timeout(Duration::from_millis(100));

    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");

    // init() sends initialize request.
    // Since server transport is not read, it won't respond.
    // So it should timeout after 100ms.
    let result = client.init().await;

    assert!(result.is_err());
    match result {
        Err(Error::Timeout { .. }) => {}
        _ => panic!("Expected timeout error, got {:?}", result),
    }
}

#[tokio::test]
async fn request_without_timeout_waits_past_the_default_deadline() {
    let (client_transport, _server_transport) = TestTransport::create_pair();

    let mut client = Client::new("test", "1.0").without_request_timeout();

    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");

    // The server transport is never read, so `initialize` has no response.
    // A bounded client would fail here; this one must still be
    // waiting.
    let result = timeout(Duration::from_millis(300), client.init()).await;

    assert!(result.is_err(), "expected the request to still be pending");
}

#[tokio::test(start_paused = true)]
async fn a_blocked_transport_ends_a_request_at_its_deadline() {
    // The server never reads, and the buffer of its transport is smaller
    // than one request, so the send of the request blocks.
    let (client_stream, _server_stream) = duplex(16);
    let mut client = Client::new("test", "1.0").with_request_timeout(Duration::from_secs(1));
    client
        .connect(Box::new(StreamTransport::new(client_stream)))
        .await
        .expect("Failed to connect");

    let result = timeout(
        Duration::from_secs(60),
        client.request::<EmptyResult>(ClientRequest::ping()),
    )
    .await
    .expect("the deadline ends a blocked send");
    assert!(
        matches!(
            result,
            Err(Error::Timeout {
                timeout_ms: 1000,
                ..
            })
        ),
        "Expected timeout error, got {result:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pending_request_keeps_the_deadline_that_started_at_its_send() {
    // The server transport is never read, so the request has no response.
    let (client_transport, _server_transport) = TestTransport::create_pair();
    let mut client = Client::new("test", "1.0");
    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");
    let pending = client
        .request::<EmptyResult>(ClientRequest::ping())
        .await
        .expect("the request is sent");

    // The deadline passes before the caller sets it, and before the first
    // poll of the response.
    sleep(Duration::from_secs(11)).await;
    let pending = pending.with_timeout(Duration::from_secs(10));
    let result = timeout(Duration::from_secs(1), pending)
        .await
        .expect("the deadline passed before the first poll");
    assert!(
        matches!(
            result,
            Err(Error::Timeout {
                timeout_ms: 10_000,
                ..
            })
        ),
        "Expected timeout error, got {result:?}"
    );
}

#[tokio::test]
async fn a_handler_client_takes_a_timeout_after_the_connect() {
    let (client_transport, _server_transport) = TestTransport::create_pair();
    let mut client = Client::new("test", "1.0")
        .with_handler(())
        .without_request_timeout();
    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");

    // The server transport is never read, so `initialize` has no response,
    // and the deadline set after the connect ends the wait.
    let mut client = client.with_request_timeout(Duration::from_millis(100));
    let result = timeout(Duration::from_secs(5), client.init())
        .await
        .expect("the request deadline ends the wait");
    assert!(
        matches!(result, Err(Error::Timeout { .. })),
        "Expected timeout error, got {result:?}"
    );
}

#[tokio::test]
async fn structured_decodes_the_content_and_fails_on_a_tool_error() {
    #[derive(Debug, Default)]
    struct ErrorConnection;

    #[async_trait::async_trait]
    impl ServerHandlerTrait for ErrorConnection {
        async fn describe(&self, _context: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("test-server")
                .with_version("1.0.0")
                .with_tools())
        }

        async fn call_tool(
            &self,
            _context: &ServerCtx,
            name: String,
            _arguments: Option<crate::Arguments>,
        ) -> Result<CallToolResponse> {
            if name == "fail" {
                // Return a tool error (isError: true) with structured
                // content
                Ok(CallToolResponse::Result(CallToolResult::error(
                    "ERR",
                    "Tool failed details",
                )))
            } else if name == "structured" {
                Ok(CallToolResponse::Result(
                    CallToolResult::new()
                        .with_structured_content(serde_json::json!({"answer": 42})),
                ))
            } else {
                Ok(CallToolResponse::Result(
                    CallToolResult::new().with_text_content("{}"),
                ))
            }
        }
    }

    let (client_transport, server_transport) = TestTransport::create_pair();
    let server = Server::new(ErrorConnection::default);
    let _server_handle = ServerHandle::from_transport(server, server_transport)
        .await
        .expect("Failed to start server");

    let mut client = Client::new("test-client", "1.0.0");
    client
        .connect(client_transport)
        .await
        .expect("Failed to connect");
    client.init().await.expect("Failed to initialize");

    let structured: serde_json::Value = client
        .call_tool("structured", ())
        .structured()
        .await
        .unwrap();
    assert_eq!(structured, serde_json::json!({"answer": 42}));

    // Call the failing tool
    let result: Result<serde_json::Value> = client.call_tool("fail", ()).structured().await;

    match result {
        Err(Error::ToolExecutionFailed { tool, message }) => {
            assert_eq!(tool, "fail");
            assert!(message.contains("Tool failed details"));
        }
        _ => panic!("Expected ToolExecutionFailed, got {:?}", result),
    }
}
