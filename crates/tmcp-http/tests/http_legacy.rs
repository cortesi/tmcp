//! The response streams of a legacy HTTP session, on the wire: which stream
//! carries a message, and how a client resumes a broken stream.

#[cfg(test)]
mod tests {
    use std::{pin::Pin, sync::Arc, time::Duration};

    use async_trait::async_trait;
    use eventsource_stream::{Event, Eventsource};
    use futures::{Stream, StreamExt};
    use reqwest::{Client as HttpClient, Response, StatusCode};
    use serde_json::{Value, json};
    use tmcp::{
        Arguments, Client, ClientCtx, ClientHandler, Error, Result, Server, ServerCtx,
        ServerHandle, ServerHandler,
        schema::{
            CallToolResponse, CallToolResult, ClientCapabilities, ClientNotification,
            ElicitRequestParams, ElicitResult, ElicitSchema, LoggingLevel, ServerDescription,
            ServerNotification, SupportedProtocolVersions,
        },
    };
    use tmcp_http::{ClientHttpExt, ServerHttpExt};
    use tokio::{sync::Semaphore, time::timeout};

    /// Longer than any prompt answer.
    const PROMPT: Duration = Duration::from_secs(5);

    /// A server whose tools send messages before their results.
    struct Talker {
        /// Lets the tool `gated` go on.
        gate: Arc<Semaphore>,
    }

    #[async_trait]
    impl ServerHandler for Talker {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("talker")
                .with_tools_list_changed()
                .with_logging())
        }

        async fn notification(
            &self,
            ctx: &ServerCtx,
            notification: ClientNotification,
        ) -> Result<()> {
            if matches!(notification, ClientNotification::Initialized { .. }) {
                ctx.send_log(LoggingLevel::Info, "welcome")?;
            }
            Ok(())
        }

        async fn call_tool(
            &self,
            ctx: &ServerCtx,
            name: String,
            _arguments: Option<Arguments>,
        ) -> Result<CallToolResponse> {
            let text = match name.as_str() {
                "quiet" => "quiet".to_owned(),
                "chatty" => {
                    ctx.send_progress("one");
                    ctx.notify(ServerNotification::tool_list_changed())?;
                    ctx.send_log(LoggingLevel::Info, "two")?;
                    "chatty".to_owned()
                }
                "gated" => {
                    ctx.send_progress("before");
                    self.gate.acquire().await.expect("the gate").forget();
                    ctx.send_progress("after");
                    "gated".to_owned()
                }
                "ask" => {
                    let form = ElicitRequestParams::form("name?", ElicitSchema::new());
                    format!("{:?}", ctx.elicit(form).await?.action)
                }
                "impatient" => {
                    let form = ElicitRequestParams::form("name?", ElicitSchema::new());
                    let limit = Duration::from_millis(1);
                    let error = ctx
                        .elicit_with_timeout(form, limit)
                        .await
                        .expect_err("late");
                    assert!(matches!(error, Error::Timeout { .. }), "{error:?}");
                    "impatient".to_owned()
                }
                _ => return Err(Error::ToolNotFound(name)),
            };
            Ok(CallToolResult::new().with_text_content(text).into())
        }
    }

    /// Start a server, and return it with the gate of its tool `gated`.
    async fn serve() -> (ServerHandle, Arc<Semaphore>) {
        let gate = Arc::new(Semaphore::new(0));
        let handler_gate = Arc::clone(&gate);
        let server = Server::new(move || Talker {
            gate: Arc::clone(&handler_gate),
        });
        (server.serve_http("127.0.0.1:0").await.unwrap(), gate)
    }

    /// One raw session.
    struct Session {
        http: HttpClient,
        url: String,
        id: String,
    }

    impl Session {
        /// Open a session, as a client that starts no GET stream.
        async fn open(server: &ServerHandle) -> Self {
            let url = format!("http://{}", server.bound_addr.as_ref().unwrap());
            let mut session = Self {
                http: HttpClient::new(),
                url,
                id: String::new(),
            };
            let response = session
                .post(json!({
                    "jsonrpc": "2.0", "id": 0, "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"elicitation": {}},
                        "clientInfo": {"name": "raw", "version": "1"},
                    },
                }))
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            session.id = response.headers()["Mcp-Session-Id"]
                .to_str()
                .unwrap()
                .to_owned();
            session
        }

        /// POST one message.
        async fn post(&self, message: Value) -> Response {
            let mut request = self
                .http
                .post(&self.url)
                .header("Accept", "application/json, text/event-stream")
                .json(&message);
            if !self.id.is_empty() {
                request = request.header("Mcp-Session-Id", &self.id);
            }
            timeout(PROMPT, request.send())
                .await
                .expect("prompt headers")
                .unwrap()
        }

        /// Call the tool `name` with the request ID and progress token `id`.
        async fn call(&self, id: u64, name: &str) -> Response {
            self.post(json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "_meta": {"progressToken": id}},
            }))
            .await
        }

        /// Open a GET stream, after the event `last` if there is one.
        async fn get(&self, last: Option<&str>) -> Response {
            let mut request = self
                .http
                .get(&self.url)
                .header("Accept", "text/event-stream")
                .header("Mcp-Session-Id", &self.id);
            if let Some(last) = last {
                request = request.header("Last-Event-ID", last);
            }
            timeout(PROMPT, request.send())
                .await
                .expect("prompt headers")
                .unwrap()
        }
    }

    /// The events of one SSE response.
    struct Events(Pin<Box<dyn Stream<Item = Event> + Send>>);

    impl Events {
        /// Read the events of `response`.
        fn of(response: Response) -> Self {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["content-type"], "text/event-stream");
            let events = response.bytes_stream().eventsource();
            Self(Box::pin(events.map(|event| event.expect("an event"))))
        }

        /// Return the ID and the message of the next event, or `None` at the
        /// end.
        async fn next(&mut self) -> Option<(String, Value)> {
            let event = timeout(PROMPT, self.0.next())
                .await
                .expect("a prompt event")?;
            Some((event.id, serde_json::from_str(&event.data).unwrap()))
        }

        /// Return the messages up to the end.
        async fn rest(mut self) -> Vec<Value> {
            let mut messages = Vec::new();
            while let Some((_, message)) = self.next().await {
                messages.push(message);
            }
            messages
        }
    }

    /// Return a short name of a message.
    fn summary(message: &Value) -> String {
        match message["method"].as_str() {
            Some("notifications/progress") => {
                let params = &message["params"];
                format!("{}: {}", params["progressToken"], params["message"])
            }
            Some("notifications/message") => format!("log {}", message["params"]["data"]),
            Some(method) => method.to_owned(),
            None => format!(
                "{}: {}",
                message["id"], message["result"]["content"][0]["text"]
            ),
        }
    }

    #[tokio::test]
    async fn a_request_that_sends_nothing_gets_json() {
        let (server, _) = serve().await;
        let session = Session::open(&server).await;
        let response = session.call(1, "quiet").await;
        assert_eq!(response.headers()["content-type"], "application/json");
        let body: Value = response.json().await.unwrap();
        assert_eq!(summary(&body), "1: \"quiet\"");
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_get_can_list_its_media_types_on_several_lines() {
        let (server, _) = serve().await;
        let session = Session::open(&server).await;
        let request = session
            .http
            .get(&session.url)
            .header("Mcp-Session-Id", &session.id)
            .header("Accept", "application/json")
            .header("Accept", "Text/Event-Stream");
        let response = timeout(PROMPT, request.send()).await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn the_messages_of_a_request_go_to_its_own_stream() {
        let (server, _) = serve().await;
        let session = Session::open(&server).await;
        let mut standing = Events::of(session.get(None).await);

        let messages = Events::of(session.call(1, "chatty").await).rest().await;
        let messages: Vec<_> = messages.iter().map(summary).collect();
        assert_eq!(messages, ["1: \"one\"", "log \"two\"", "1: \"chatty\""]);

        // Only the change of the tool list concerns the whole server.
        server.send_server_notification(&ServerNotification::logging_message(
            LoggingLevel::Info,
            None,
            json!("last"),
        ));
        for expected in ["notifications/tools/list_changed", "log \"last\""] {
            let (_, message) = standing.next().await.unwrap();
            assert_eq!(summary(&message), expected);
        }
        drop(standing);
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_client_without_a_get_stream_can_answer_an_ask() {
        let (server, _) = serve().await;
        let session = Session::open(&server).await;
        let mut events = Events::of(session.call(1, "ask").await);
        let (_, ask) = events.next().await.unwrap();
        assert_eq!(ask["method"], "elicitation/create");
        let answer = json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"action": "decline"}});
        assert_eq!(session.post(answer).await.status(), StatusCode::ACCEPTED);
        let messages = events.rest().await;
        assert_eq!(messages.len(), 1);
        assert_eq!(summary(&messages[0]), "1: \"Decline\"");
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn the_withdrawal_of_an_ask_follows_the_ask() {
        let (server, _) = serve().await;
        let session = Session::open(&server).await;
        let messages = Events::of(session.call(1, "impatient").await).rest().await;
        let names: Vec<_> = messages.iter().map(summary).collect();
        assert_eq!(
            names,
            [
                "elicitation/create",
                "notifications/cancelled",
                "1: \"impatient\""
            ]
        );
        assert_eq!(messages[1]["params"]["requestId"], messages[0]["id"]);
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_broken_response_stream_resumes_after_its_last_event() {
        let (server, gate) = serve().await;
        let session = Session::open(&server).await;
        let mut events = Events::of(session.call(1, "gated").await);
        let (last, message) = events.next().await.unwrap();
        assert_eq!(summary(&message), "1: \"before\"");
        drop(events);

        // The messages of other streams stay out of the resumed one.
        server.send_server_notification(&ServerNotification::tool_list_changed());
        let other = Events::of(session.call(2, "chatty").await).rest().await;
        assert_eq!(other.len(), 3);

        let mut events = Events::of(session.get(Some(&last)).await);
        gate.add_permits(1);
        let (after, message) = events.next().await.unwrap();
        assert_eq!(summary(&message), "1: \"after\"");
        let (end, message) = events.next().await.unwrap();
        assert_eq!(summary(&message), "1: \"gated\"");
        assert!(
            events.next().await.is_none(),
            "the response ends the stream"
        );

        // A stream can break as its response arrives.
        let replayed = Events::of(session.get(Some(&after)).await).rest().await;
        assert_eq!(replayed.len(), 1);
        assert_eq!(summary(&replayed[0]), "1: \"gated\"");

        // Nothing comes after the response.
        let refused = session.get(Some(&end)).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn the_get_stream_carries_what_no_stream_carried_before() {
        let (server, _) = serve().await;
        let session = Session::open(&server).await;
        // The server logs a message before the client opens its stream.
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        session.post(initialized).await;
        let mut standing = Events::of(session.get(None).await);
        let (first, message) = standing.next().await.unwrap();
        assert_eq!(summary(&message), "log \"welcome\"");

        server.send_server_notification(&ServerNotification::tool_list_changed());
        let (_, message) = standing.next().await.unwrap();
        assert_eq!(summary(&message), "notifications/tools/list_changed");
        drop(standing);

        let mut standing = Events::of(session.get(Some(&first)).await);
        let (_, message) = standing.next().await.unwrap();
        assert_eq!(summary(&message), "notifications/tools/list_changed");
        drop(standing);
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_request_id_in_use_is_refused() {
        let (server, gate) = serve().await;
        let session = Session::open(&server).await;
        let mut events = Events::of(session.call(1, "gated").await);
        events.next().await.unwrap();
        let refused = session.call(1, "quiet").await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let body: Value = refused.json().await.unwrap();
        assert_eq!(body["error"]["code"], -32600);

        gate.add_permits(1);
        let messages = events.rest().await;
        assert_eq!(summary(messages.last().unwrap()), "1: \"gated\"");
        server.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_cancellation_ends_the_response_stream() {
        let (server, _) = serve().await;
        let session = Session::open(&server).await;
        let mut events = Events::of(session.call(1, "gated").await);
        events.next().await.unwrap();
        let cancel = json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1},
        });
        session.post(cancel).await;
        assert!(events.next().await.is_none());
        server.stop().await.unwrap();
    }

    /// A user who declines everything.
    struct Declining;

    #[async_trait]
    impl ClientHandler for Declining {
        async fn elicit(
            &self,
            _ctx: &ClientCtx,
            _params: ElicitRequestParams,
        ) -> Result<ElicitResult> {
            Ok(ElicitResult::decline())
        }
    }

    #[tokio::test]
    async fn a_client_answers_an_ask_right_after_it_connects() {
        let (server, _) = serve().await;
        let url = format!("http://{}", server.bound_addr.as_ref().unwrap());
        for version in ["2025-11-25", "2025-06-18"] {
            let versions = SupportedProtocolVersions::new([version.into()]).unwrap();
            let mut client = Client::new("client", "1")
                .with_protocol_versions(versions)
                .with_capabilities(ClientCapabilities::default().with_elicitation())
                .with_handler(Declining);
            client.connect_http(&url).await.unwrap();
            let result = timeout(PROMPT, client.call_tool("ask", json!({})))
                .await
                .expect("a prompt result")
                .unwrap();
            assert_eq!(json!(result)["content"][0]["text"], "Decline", "{version}");
        }
        server.stop().await.unwrap();
    }
}
