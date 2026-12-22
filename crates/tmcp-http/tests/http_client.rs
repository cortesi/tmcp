//! The HTTP client transport against scripted servers: how requests fail, how
//! they share the connection, and how they end.

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        future::pending,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use axum::{
        Json, Router,
        body::{Body, Bytes},
        extract::State,
        http::{HeaderMap, StatusCode, header},
        response::{IntoResponse, Response},
        routing,
    };
    use futures::{StreamExt, stream};
    use serde_json::{Value, json};
    use tmcp::{
        AuthChallenge, Client, Error,
        schema::{ClientRequest, ListToolsResult, SubscriptionFilter, SupportedProtocolVersions},
    };
    use tmcp_http::ClientHttpExt;
    use tokio::{
        net::TcpListener,
        sync::{Semaphore, mpsc},
        time::{Instant, timeout},
    };

    /// Longer than any prompt answer, and shorter than each timeout of the
    /// client.
    const PROMPT: Duration = Duration::from_secs(5);

    /// What a scripted server does with one request.
    type Script = Arc<dyn Fn(&Value) -> Reply + Send + Sync>;

    /// The answer of a scripted server.
    enum Reply {
        /// Answer at once.
        Now(Response),
        /// Answer once the semaphore gives a permit.
        After(Arc<Semaphore>, Response),
    }

    impl<R: IntoResponse> From<R> for Reply {
        fn from(response: R) -> Self {
            Self::Now(response.into_response())
        }
    }

    /// Serve `script` for each POST, and return the URL of the server.
    async fn stub(script: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> String {
        async fn handle(State(script): State<Script>, Json(body): Json<Value>) -> Response {
            match script(&body) {
                Reply::Now(response) => response,
                Reply::After(gate, response) => {
                    gate.acquire().await.expect("the gate is open").forget();
                    response
                }
            }
        }
        let script: Script = Arc::new(script);
        let router = Router::new()
            .route("/", routing::post(handle))
            .with_state(script);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        url
    }

    /// A JSON-RPC result that answers `body`.
    fn result(body: &Value, result: &Value) -> Reply {
        Json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result})).into()
    }

    /// The answer to the requests that open a connection of either era.
    fn handshake(body: &Value) -> Reply {
        match body["method"].as_str() {
            Some("server/discover") => result(
                body,
                &json!({
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {"listChanged": true}},
                }),
            ),
            Some("initialize") => result(
                body,
                &json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "stub", "version": "1"},
                }),
            ),
            _ => StatusCode::ACCEPTED.into(),
        }
    }

    /// Connect a client of `versions` to `url`.
    async fn connect(url: &str, versions: SupportedProtocolVersions) -> tmcp::Result<Client> {
        let mut client = Client::new("client", "1").with_protocol_versions(versions);
        timeout(PROMPT, client.connect_http(url))
            .await
            .expect("the connection settles promptly")?;
        Ok(client)
    }

    /// Return an SSE response that sends `events`, stays open, and reports on
    /// `closed` when the client closes it.
    fn open_stream(events: &[Value], closed: mpsc::UnboundedSender<Value>, id: Value) -> Response {
        /// Reports the end of the stream that owns it.
        struct Report(mpsc::UnboundedSender<Value>, Value);
        impl Drop for Report {
            fn drop(&mut self) {
                self.0.send(self.1.clone()).ok();
            }
        }
        let events: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let report = Report(closed, id);
        let body = stream::once(async move { Ok::<_, Infallible>(Bytes::from(events)) }).chain(
            stream::once(async move {
                let _report = report;
                pending().await
            }),
        );
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(body),
        )
            .into_response()
    }

    /// The acknowledgment of the subscription that `body` asks for.
    fn acknowledgment(body: &Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": {
                "_meta": {"io.modelcontextprotocol/subscriptionId": body["id"]},
                "notifications": {"toolsListChanged": true},
            },
        })
    }

    /// The filter of the test subscriptions.
    fn filter() -> SubscriptionFilter {
        SubscriptionFilter::default().with_tools_list_changed()
    }

    #[tokio::test]
    async fn an_error_body_without_an_id_fails_the_request_of_its_post() {
        let url = stub(|body| match body["method"].as_str() {
            Some("server/discover" | "tools/list") => (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "jsonrpc": "2.0", "id": null,
                    "error": {"code": -32000, "message": "no session"},
                })),
            )
                .into(),
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::default())
            .await
            .expect("the client falls back to the legacy handshake");

        let error = timeout(PROMPT, client.list_tools(None))
            .await
            .expect("the request fails promptly")
            .expect_err("the server refused the request");
        assert!(matches!(error, Error::Protocol(_)), "got {error:?}");
    }

    #[tokio::test]
    async fn an_http_failure_is_a_local_transport_error() {
        let url = stub(|body| match body["method"].as_str() {
            Some("tools/list") => (StatusCode::BAD_GATEWAY, "bad gateway").into(),
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::modern_only())
            .await
            .expect("connect");
        let error = client.list_tools(None).await.expect_err("a 502");
        assert!(
            matches!(&error, Error::Transport(message) if message.contains("502")),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn an_unauthorized_connection_reports_the_challenge() {
        let url = stub(|_| {
            (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    "Bearer resource_metadata=\"https://example.com/prm\", scope=\"a b\"",
                )],
            )
                .into()
        })
        .await;
        for versions in [
            SupportedProtocolVersions::default(),
            SupportedProtocolVersions::modern_only(),
            SupportedProtocolVersions::legacy_only(),
        ] {
            let error = connect(&url, versions).await.err().expect("a 401");
            let Error::AuthorizationFailed {
                challenge: Some(challenge),
                ..
            } = error
            else {
                panic!("expected a challenge, got {error:?}");
            };
            assert_eq!(
                *challenge,
                AuthChallenge {
                    error: None,
                    scopes: vec!["a".to_owned(), "b".to_owned()],
                    resource_metadata: Some("https://example.com/prm".to_owned()),
                }
            );
        }
    }

    #[tokio::test]
    async fn a_forbidden_request_reports_the_scopes_that_it_needs() {
        let url = stub(|body| match body["method"].as_str() {
            Some("tools/list") => (
                StatusCode::FORBIDDEN,
                [(
                    header::WWW_AUTHENTICATE,
                    "Bearer error=\"insufficient_scope\", scope=\"files:write\"",
                )],
                Json(json!({
                    "jsonrpc": "2.0", "id": body["id"],
                    "error": {"code": -32603, "message": "forbidden"},
                })),
            )
                .into(),
            Some("prompts/list") => StatusCode::FORBIDDEN.into(),
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::modern_only())
            .await
            .expect("connect");
        let error = client.list_tools(None).await.expect_err("a 403");
        assert!(
            matches!(
                &error,
                Error::AuthorizationFailed { challenge: Some(challenge), .. }
                    if challenge.error.as_deref() == Some("insufficient_scope")
                        && challenge.scopes == ["files:write"]
            ),
            "got {error:?}"
        );

        // A 403 without a challenge is no request for authorization.
        let error = client.list_prompts(None).await.expect_err("a 403");
        assert!(matches!(error, Error::Transport(_)), "got {error:?}");
    }

    #[tokio::test]
    async fn open_subscriptions_leave_room_for_requests_and_cancellations() {
        let (closed_tx, mut closed) = mpsc::unbounded_channel();
        let url = stub(move |body| match body["method"].as_str() {
            Some("subscriptions/listen") => open_stream(
                &[acknowledgment(body)],
                closed_tx.clone(),
                body["id"].clone(),
            )
            .into(),
            Some("tools/list") => result(body, &json!({"resultType": "complete", "tools": []})),
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::modern_only())
            .await
            .expect("connect");
        let mut subscriptions = Vec::new();
        for _ in 0..9 {
            let subscription = timeout(PROMPT, client.listen(filter()))
                .await
                .expect("the subscription opens promptly")
                .expect("listen");
            subscriptions.push(subscription);
        }
        timeout(PROMPT, client.list_tools(None))
            .await
            .expect("the request is answered promptly")
            .expect("list");

        let dropped = subscriptions.remove(0);
        let id = json!(dropped.id());
        drop(dropped);
        let ended = timeout(PROMPT, closed.recv()).await.expect("a closed POST");
        assert_eq!(ended, Some(id));
    }

    #[tokio::test]
    async fn a_queued_request_blocks_no_cancellation() {
        let (closed_tx, mut closed) = mpsc::unbounded_channel();
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let url = stub(move |body| match body["method"].as_str() {
            Some("tools/list") => {
                started_tx.send(body["id"].clone()).ok();
                open_stream(&[], closed_tx.clone(), body["id"].clone()).into()
            }
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::modern_only())
            .await
            .expect("connect");
        let mut calls = Vec::new();
        for _ in 0..9 {
            let call = client
                .request::<ListToolsResult>(ClientRequest::list_tools(None), None)
                .await
                .expect("send");
            calls.push(call);
        }
        for _ in 0..8 {
            started.recv().await.expect("a call starts");
        }
        drop(calls.remove(0));
        timeout(PROMPT, closed.recv()).await.expect("a closed POST");
        timeout(PROMPT, started.recv())
            .await
            .expect("the queued call takes the free slot");
    }

    #[tokio::test]
    async fn a_queued_legacy_request_is_never_sent_after_its_cancellation() {
        let gate = Arc::new(Semaphore::new(0));
        let stub_gate = Arc::clone(&gate);
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let url = stub(move |body| match body["method"].as_str() {
            Some("tools/list") => {
                let cursor = body["params"]["cursor"].as_str().map(str::to_owned);
                started_tx.send(cursor).ok();
                let body = json!({"jsonrpc": "2.0", "id": body["id"], "result": {"tools": []}});
                Reply::After(Arc::clone(&stub_gate), Json(body).into_response())
            }
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::legacy_only())
            .await
            .expect("connect");
        let send = |cursor: &'static str| {
            client.request::<ListToolsResult>(ClientRequest::list_tools(Some(cursor.into())), None)
        };
        let mut running = Vec::new();
        for _ in 0..8 {
            running.push(send("running").await.expect("send"));
        }
        for _ in 0..8 {
            started.recv().await.expect("a call starts");
        }
        drop(send("abandoned").await.expect("send"));
        let last = send("last").await.expect("send");
        gate.add_permits(9);
        assert_eq!(started.recv().await, Some(Some("last".to_owned())));
        last.await.expect("the last call is answered");
    }

    #[tokio::test]
    async fn dropping_the_client_closes_its_streams() {
        let (closed_tx, mut closed) = mpsc::unbounded_channel();
        let url = stub(move |body| match body["method"].as_str() {
            Some("subscriptions/listen") => open_stream(
                &[acknowledgment(body)],
                closed_tx.clone(),
                body["id"].clone(),
            )
            .into(),
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::modern_only())
            .await
            .expect("connect");
        let subscription = client.listen(filter()).await.expect("listen");
        drop(client);
        let ended = timeout(PROMPT, closed.recv()).await.expect("a closed POST");
        assert_eq!(ended, Some(json!(subscription.id())));
    }

    #[tokio::test]
    async fn a_stream_without_a_response_is_a_local_transport_error() {
        let url = stub(|body| match body["method"].as_str() {
            Some("subscriptions/listen") => {
                ([(header::CONTENT_TYPE, "text/event-stream")], "").into()
            }
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::modern_only())
            .await
            .expect("connect");
        let error = client
            .listen(filter())
            .await
            .map(drop)
            .expect_err("the server lost the stream");
        assert!(matches!(error, Error::Transport(_)), "got {error:?}");
    }

    #[tokio::test]
    async fn a_lost_subscription_differs_from_a_closed_one() {
        for closes in [true, false] {
            let url = stub(move |body| match body["method"].as_str() {
                Some("subscriptions/listen") => {
                    let mut events = format!("data: {}\n\n", acknowledgment(body));
                    if closes {
                        let result = json!({
                            "jsonrpc": "2.0", "id": body["id"],
                            "result": {"resultType": "complete"}
                        });
                        events.push_str(&format!("data: {result}\n\n"));
                    }
                    ([(header::CONTENT_TYPE, "text/event-stream")], events).into()
                }
                _ => handshake(body),
            })
            .await;
            let client = connect(&url, SupportedProtocolVersions::modern_only())
                .await
                .expect("connect");
            let mut subscription = client.listen(filter()).await.expect("listen");
            let last = timeout(PROMPT, subscription.next()).await.expect("the end");
            if closes {
                assert!(last.is_none(), "{last:?}");
            } else {
                assert!(matches!(last, Some(Err(Error::Transport(_)))), "{last:?}");
            }
        }
    }

    #[tokio::test]
    async fn static_headers_reach_the_server() {
        async fn handle(headers: HeaderMap, Json(body): Json<Value>) -> Response {
            if headers.get("X-Team").is_none_or(|team| team != "blue") {
                return StatusCode::BAD_REQUEST.into_response();
            }
            match handshake(&body) {
                Reply::Now(response) | Reply::After(_, response) => response,
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let router = Router::new().route("/", routing::post(handle));
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });

        let mut headers = HeaderMap::new();
        headers.insert("X-Team", "blue".parse().expect("header"));
        Client::new("client", "1")
            .with_protocol_versions(SupportedProtocolVersions::modern_only())
            .connect_http_with_headers(&url, headers)
            .await
            .expect("connect");
    }

    /// An SSE response with `events`, which then closes.
    fn closing_stream(events: &str) -> Response {
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            events.to_owned(),
        )
            .into_response()
    }

    /// A GET that a scripted session received: its `Last-Event-ID`, and when.
    type Get = (Option<String>, Instant);

    /// Serve a legacy session: `post` answers each POST, and `get` each GET
    /// from its `Last-Event-ID`. Returns the URL and the GETs.
    async fn stub_session(
        post: impl Fn(&Value) -> Response + Clone + Send + Sync + 'static,
        get: impl Fn(Option<&str>) -> Response + Clone + Send + Sync + 'static,
    ) -> (String, mpsc::UnboundedReceiver<Get>) {
        let (seen, gets) = mpsc::unbounded_channel();
        let handle_post = async move |Json(body): Json<Value>| {
            let mut response = post(&body);
            let id = "session".parse().expect("header");
            response.headers_mut().insert("mcp-session-id", id);
            response
        };
        let handle_get = async move |headers: HeaderMap| {
            let last = headers
                .get("last-event-id")
                .map(|id| id.to_str().expect("an ID").to_owned());
            seen.send((last.clone(), Instant::now())).ok();
            get(last.as_deref())
        };
        let router = Router::new().route("/", routing::post(handle_post).get(handle_get));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        (url, gets)
    }

    /// The response of a handshake message.
    fn handshake_response(body: &Value) -> Response {
        match handshake(body) {
            Reply::Now(response) | Reply::After(_, response) => response,
        }
    }

    /// An SSE stream that stays open and says nothing.
    fn idle_stream() -> Response {
        let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
        ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
    }

    /// Return the next GET of a scripted session.
    async fn next_get(gets: &mut mpsc::UnboundedReceiver<Get>) -> Get {
        timeout(PROMPT, gets.recv())
            .await
            .expect("a prompt GET")
            .expect("the server runs")
    }

    #[tokio::test]
    async fn a_legacy_response_stream_that_closes_early_resumes_after_its_retry_time() {
        // The retry field comes with an event, or in a block of its own.
        for opening in [
            "id: a\nretry: 400\ndata: \n\n",
            "id: a\ndata: \n\nretry: 400\n\n",
        ] {
            let closed = Arc::new(Mutex::new(Instant::now()));
            let posted = Arc::clone(&closed);
            let failed = Arc::new(AtomicBool::new(false));
            let (url, mut gets) = stub_session(
                move |body| match body["method"].as_str() {
                    Some("tools/list") => {
                        *posted.lock().unwrap() = Instant::now();
                        closing_stream(opening)
                    }
                    _ => handshake_response(body),
                },
                move |last| match last {
                    None => idle_stream(),
                    // A server error can pass.
                    Some("b") if !failed.swap(true, Ordering::SeqCst) => {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    }
                    Some("a") => closing_stream("id: b\nretry: 1\ndata: \n\n"),
                    // The first request after `initialize`.
                    Some(_) => closing_stream(
                        "id: c\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"req-2\",\"result\":{\"tools\":[]}}\n\n",
                    ),
                },
            )
            .await;
            let client = connect(&url, SupportedProtocolVersions::legacy_only())
                .await
                .expect("connect");
            assert_eq!(next_get(&mut gets).await.0, None);
            let request = client
                .request::<ListToolsResult>(ClientRequest::list_tools(None), None)
                .await
                .expect("send");
            assert_eq!(json!(request.id()), json!("req-2"));
            timeout(PROMPT, request)
                .await
                .expect("a prompt response")
                .expect("the resumed stream has the response");

            let (last, resumed) = next_get(&mut gets).await;
            assert_eq!(last.as_deref(), Some("a"));
            let waited = resumed - *closed.lock().unwrap();
            assert!(waited >= Duration::from_millis(400), "{waited:?}");
            for _ in 0..2 {
                assert_eq!(next_get(&mut gets).await.0.as_deref(), Some("b"));
            }
        }
    }

    #[tokio::test]
    async fn a_response_stream_that_cannot_resume_fails_its_request() {
        for (events, resumes) in [("data: \n\n", false), ("id: a\nretry: 1\ndata: \n\n", true)] {
            let (url, mut gets) = stub_session(
                move |body| match body["method"].as_str() {
                    Some("tools/list") => closing_stream(events),
                    _ => handshake_response(body),
                },
                |last| match last {
                    None => idle_stream(),
                    Some(_) => StatusCode::BAD_REQUEST.into_response(),
                },
            )
            .await;
            let client = connect(&url, SupportedProtocolVersions::legacy_only())
                .await
                .expect("connect");
            next_get(&mut gets).await;
            let error = timeout(PROMPT, client.list_tools(None))
                .await
                .expect("a prompt failure")
                .expect_err("the response is lost");
            assert!(matches!(error, Error::Transport(_)), "got {error:?}");
            assert_eq!(gets.try_recv().is_ok(), resumes);
        }
    }

    #[tokio::test]
    async fn the_get_stream_waits_for_its_own_retry_time_and_resumes_after_its_own_event() {
        let (url, mut gets) = stub_session(
            |body| match body["method"].as_str() {
                Some("tools/list") => {
                    let response =
                        json!({"jsonrpc": "2.0", "id": body["id"], "result": {"tools": []}});
                    closing_stream(&format!("id: post\ndata: {response}\n\n"))
                }
                _ => handshake_response(body),
            },
            |last| match last {
                None => closing_stream("id: get\nretry: 600\ndata: \n\n"),
                Some(_) => idle_stream(),
            },
        )
        .await;
        let client = connect(&url, SupportedProtocolVersions::legacy_only())
            .await
            .expect("connect");
        let (_, first) = next_get(&mut gets).await;
        client.list_tools(None).await.expect("list");
        let (last, second) = next_get(&mut gets).await;
        assert_eq!(last.as_deref(), Some("get"));
        let waited = second - first;
        assert!(waited >= Duration::from_millis(600), "{waited:?}");
    }

    #[tokio::test]
    async fn a_cancelled_legacy_request_closes_its_stream_and_tells_the_server() {
        let (closed_tx, mut closed) = mpsc::unbounded_channel();
        let (cancelled_tx, mut cancelled) = mpsc::unbounded_channel();
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let url = stub(move |body| match body["method"].as_str() {
            Some("tools/list") => {
                started_tx.send(()).ok();
                open_stream(&[], closed_tx.clone(), body["id"].clone()).into()
            }
            Some("notifications/cancelled") => {
                cancelled_tx.send(body["params"]["requestId"].clone()).ok();
                StatusCode::ACCEPTED.into()
            }
            _ => handshake(body),
        })
        .await;
        let client = connect(&url, SupportedProtocolVersions::legacy_only())
            .await
            .expect("connect");
        let request = client
            .request::<ListToolsResult>(ClientRequest::list_tools(None), None)
            .await
            .expect("send");
        let id = json!(request.id());
        started.recv().await.expect("the request starts");
        drop(request);
        let notice = timeout(PROMPT, cancelled.recv()).await.expect("a notice");
        assert_eq!(notice, Some(id.clone()));
        let ended = timeout(PROMPT, closed.recv()).await.expect("a closed POST");
        assert_eq!(ended, Some(id));
    }
}
