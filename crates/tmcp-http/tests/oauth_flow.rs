//! The authorization path of a client from the first refusal to a
//! connection, against scripted resource and authorization servers.

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        future::pending,
        io,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use async_trait::async_trait;
    use axum::{
        Form, Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode, Uri, header},
        response::{IntoResponse, Redirect, Response},
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use tmcp::{AuthChallenge, Client, Error, Result, schema::SupportedProtocolVersions};
    use tmcp_http::{
        ClientHttpExt,
        auth::{
            AuthorizationCallback, AuthorizationServerMetadata, ClientMetadata, OAuth2Client,
            OAuth2Config, OAuth2Token, ProtectedResource, TokenStore, TokenStoreGuard,
        },
    };
    use tokio::{
        net::{TcpListener, TcpSocket, TcpStream},
        sync::{Semaphore, mpsc},
        time::timeout,
    };
    use tracing::{Level, subscriber::set_default};
    use url::Url;

    /// The redirect URL of the test client.
    const REDIRECT: &str = "http://localhost:3000/callback";

    /// The documents and the log of one scripted server.
    #[derive(Default)]
    struct Script {
        /// The JSON documents to serve, by path.
        documents: HashMap<String, Value>,
        /// The body of each registration request.
        registrations: Vec<Value>,
        /// What the server adds to each registration response.
        registered: Value,
        /// The authorization header and the form of each token request.
        tokens: Vec<(Option<String>, HashMap<String, String>)>,
    }

    /// A scripted server, which is a resource and its authorization server.
    #[derive(Clone, Default)]
    struct Stub(Arc<Mutex<Script>>);

    impl Stub {
        /// Serve the stub, and return it with its origin.
        async fn serve() -> (Self, String) {
            async fn document(State(stub): State<Stub>, uri: Uri) -> Response {
                let documents = &stub.0.lock().unwrap().documents;
                let document = documents.get(uri.path()).cloned();
                match document {
                    Some(document) => Json(document).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
            async fn register(State(stub): State<Stub>, Json(body): Json<Value>) -> Response {
                let mut script = stub.0.lock().unwrap();
                script.registrations.push(body);
                let mut response = json!({"client_id": "registered"});
                if let Some(extra) = script.registered.as_object() {
                    response.as_object_mut().unwrap().extend(extra.clone());
                }
                (StatusCode::CREATED, Json(response)).into_response()
            }
            async fn token(
                State(stub): State<Stub>,
                headers: HeaderMap,
                Form(form): Form<HashMap<String, String>>,
            ) -> Json<Value> {
                let authorization = headers
                    .get(header::AUTHORIZATION)
                    .map(|value| value.to_str().unwrap().to_owned());
                let mut script = stub.0.lock().unwrap();
                script.tokens.push((authorization, form));
                let number = script.tokens.len();
                Json(json!({
                    "access_token": format!("token-{number}"),
                    "token_type": "Bearer",
                    "refresh_token": format!("refresh-{number}"),
                    "expires_in": 3600,
                }))
            }
            /// A server that needs a first token for any request, and a
            /// second one to list the tools.
            async fn mcp(headers: HeaderMap, Json(body): Json<Value>) -> Response {
                let token = headers
                    .get(header::AUTHORIZATION)
                    .map_or("", |value| value.to_str().unwrap());
                let refuse = |status: StatusCode, challenge: &'static str| {
                    (
                        status,
                        [(header::WWW_AUTHENTICATE, challenge)],
                        Json(json!({"error": "refused"})),
                    )
                        .into_response()
                };
                let result = match (body["method"].as_str(), token) {
                    (_, "") => return refuse(StatusCode::UNAUTHORIZED, "Bearer scope=\"basic\""),
                    (Some("tools/list"), "Bearer token-1") => {
                        return refuse(
                            StatusCode::FORBIDDEN,
                            "Bearer error=\"insufficient_scope\", scope=\"tools\"",
                        );
                    }
                    (Some("server/discover"), _) => json!({
                        "resultType": "complete",
                        "supportedVersions": ["2026-07-28"],
                        "capabilities": {"tools": {}},
                    }),
                    _ => json!({"resultType": "complete", "tools": []}),
                };
                Json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result})).into_response()
            }
            let stub = Self::default();
            let router = Router::new()
                .route("/register", post(register))
                .route("/token", post(token))
                .route("/mcp", post(mcp))
                .fallback(get(document))
                .with_state(stub.clone());
            let origin = listen(router).await;
            stub.publish(
                "/.well-known/oauth-protected-resource/mcp",
                json!({
                    "resource": format!("{origin}/mcp"),
                    "authorization_servers": [origin],
                    "scopes_supported": ["profile"],
                }),
            );
            stub.publish(
                "/.well-known/oauth-authorization-server",
                server_document(&origin),
            );
            (stub, origin)
        }

        /// Publish one document.
        fn publish(&self, path: &str, document: Value) {
            let mut script = self.0.lock().unwrap();
            script.documents.insert(path.to_owned(), document);
        }

        /// Return the metadata of the authorization server at `origin`, with
        /// the fields of `changes`; a null removes its field.
        async fn metadata(&self, origin: &str, changes: Value) -> AuthorizationServerMetadata {
            let mut document = server_document(origin);
            for (name, value) in changes.as_object().unwrap() {
                document[name] = value.clone();
            }
            document
                .as_object_mut()
                .unwrap()
                .retain(|_, value| !value.is_null());
            self.publish("/.well-known/oauth-authorization-server", document);
            AuthorizationServerMetadata::discover(origin)
                .await
                .expect("metadata")
        }

        /// Return the last token request.
        fn last_token_request(&self) -> (Option<String>, HashMap<String, String>) {
            let script = self.0.lock().unwrap();
            script.tokens.last().cloned().expect("a token request")
        }
    }

    /// The metadata of the authorization server at `origin`.
    fn server_document(origin: &str) -> Value {
        json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "code_challenge_methods_supported": ["S256"],
        })
    }

    /// Serve `router`, and return its origin.
    async fn listen(router: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        origin
    }

    /// Return the parameters of an authorization URL.
    fn query(url: &Url) -> HashMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    /// Return the redirect with which the server grants the request at `url`.
    fn grant(url: &Url) -> String {
        format!("{REDIRECT}?code=code&state={}", query(url)["state"])
    }

    /// Complete a flow of `client`.
    async fn sign_in(client: &OAuth2Client) -> Result<OAuth2Token> {
        let flow = client.begin_authorization();
        let callback = grant(flow.auth_url()).parse()?;
        client.exchange_code(flow, callback).await
    }

    /// Authorize for `challenge`: on `current` while its authorization server
    /// stays the same, and else as a new client.
    async fn authorize(
        endpoint: &str,
        challenge: Option<&AuthChallenge>,
        current: Option<Arc<OAuth2Client>>,
        seen: &mut Vec<Url>,
    ) -> Result<Arc<OAuth2Client>> {
        let resource = ProtectedResource::discover(endpoint, challenge).await?;
        let server = resource.authorization_server(None).await?;
        let oauth = match current {
            Some(oauth) if oauth.config().issuer.as_ref() == Some(&server.issuer) => oauth,
            _ => {
                let client = ClientMetadata::new("test", REDIRECT).with_scopes(&resource.scopes());
                let config =
                    OAuth2Config::register(&server, &client, &resource.metadata.resource).await?;
                Arc::new(OAuth2Client::new(config)?)
            }
        };
        let flow = oauth.begin_step_up(&resource.challenge_scopes);
        seen.push(flow.auth_url().clone());
        let callback = grant(flow.auth_url()).parse()?;
        oauth.exchange_code(flow, callback).await?;
        Ok(oauth)
    }

    #[tokio::test]
    async fn a_client_authorizes_from_challenges_and_steps_up() {
        let (stub, origin) = Stub::serve().await;
        let endpoint = format!("{origin}/mcp");
        let versions = SupportedProtocolVersions::modern_only();
        let mut client = Client::new("test", "1").with_protocol_versions(versions);
        let mut urls = Vec::new();

        let Err(Error::AuthorizationFailed { challenge, .. }) =
            client.connect_http(&endpoint).await
        else {
            panic!("the server needs a token");
        };
        let oauth = authorize(&endpoint, challenge.as_deref(), None, &mut urls)
            .await
            .expect("authorize");
        client
            .connect_http_with_oauth(&endpoint, Arc::clone(&oauth))
            .await
            .expect("connect");

        let Err(Error::AuthorizationFailed { challenge, .. }) = client.list_tools(None).await
        else {
            panic!("the request needs more scopes");
        };
        let same = authorize(&endpoint, challenge.as_deref(), Some(oauth), &mut urls)
            .await
            .expect("step up");
        client
            .list_tools(None)
            .await
            .expect("the connection has the new token");

        assert_eq!(query(&urls[0])["scope"], "basic");
        assert_eq!(query(&urls[1])["scope"], "basic tools");
        assert_eq!(query(&urls[1])["resource"], endpoint);
        assert_eq!(same.scopes(), ["basic", "tools"]);
        assert_eq!(stub.0.lock().unwrap().registrations.len(), 1);

        // A refresh keeps the granted scopes by naming none.
        same.refresh_access_token().await.expect("refresh");
        let (_, form) = stub.last_token_request();
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["resource"], endpoint);
        assert!(!form.contains_key("scope"));
    }

    #[tokio::test]
    async fn an_abandoned_step_up_changes_nothing() {
        let (stub, origin) = Stub::serve().await;
        let server = stub.metadata(&origin, json!({})).await;
        let config = OAuth2Config::new(&server, "client", REDIRECT, "").unwrap();
        let client = OAuth2Client::new(config.with_scopes(["basic"])).unwrap();
        let flow = client.begin_step_up(&["tools".to_owned(), "basic".to_owned()]);
        let parameters = query(flow.auth_url());
        assert_eq!(parameters["scope"], "basic tools");
        assert!(!parameters.contains_key("resource"));
        assert_eq!(client.scopes(), ["basic"]);
    }

    #[tokio::test]
    async fn the_scopes_come_from_the_challenge_and_then_the_metadata() {
        let (_stub, origin) = Stub::serve().await;
        let endpoint = format!("{origin}/mcp");
        let discover = async |challenge: AuthChallenge| {
            ProtectedResource::discover(&endpoint, Some(&challenge))
                .await
                .expect("discover")
                .scopes()
        };
        assert_eq!(discover(AuthChallenge::default()).await, ["profile"]);
        // The scopes count also when the metadata URL is missing or fails.
        for resource_metadata in [None, Some(format!("{origin}/missing"))] {
            let challenge = AuthChallenge {
                scopes: vec!["files".to_owned()],
                resource_metadata,
                error: None,
            };
            assert_eq!(discover(challenge).await, ["files"]);
        }
    }

    #[tokio::test]
    async fn resource_metadata_describes_the_endpoint_or_its_origin() {
        let (stub, origin) = Stub::serve().await;
        let document =
            |resource: String| json!({"resource": resource, "authorization_servers": [origin]});
        let endpoint = format!("{origin}/other");
        let discover = async || ProtectedResource::discover(&endpoint, None).await;

        // The document of the origin names the origin, exactly as written.
        stub.publish(
            "/.well-known/oauth-protected-resource",
            document(origin.clone()),
        );
        let resource = discover().await.expect("the document of the origin");
        assert_eq!(resource.metadata.resource, origin);
        stub.publish(
            "/.well-known/oauth-protected-resource",
            document(endpoint.clone()),
        );
        discover().await.expect("the endpoint is right anywhere");

        // The document of the path cannot name another resource.
        stub.publish(
            "/.well-known/oauth-protected-resource",
            document(format!("{origin}/third")),
        );
        stub.publish(
            "/.well-known/oauth-protected-resource/other",
            document(origin.clone()),
        );
        let error = discover().await.unwrap_err();
        assert!(matches!(error, Error::AuthorizationFailed { .. }));
    }

    #[tokio::test]
    async fn only_an_advertised_authorization_server_is_used() {
        let (_stub, origin) = Stub::serve().await;
        let resource = ProtectedResource::discover(&format!("{origin}/mcp"), None)
            .await
            .expect("discover");
        let server = resource.authorization_server(Some(&origin)).await;
        assert_eq!(server.expect("the advertised server").issuer, origin);
        assert!(
            resource
                .authorization_server(Some("https://other.example.com"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn metadata_must_name_exactly_its_issuer() {
        let (stub, origin) = Stub::serve().await;
        let port = origin.rsplit(':').next().unwrap();
        for issuer in [
            format!("{origin}/"),
            format!("HTTP://127.0.0.1:{port}"),
            "https://other.example.com".to_owned(),
        ] {
            let mut document = server_document(&origin);
            document["issuer"] = json!(issuer);
            stub.publish("/.well-known/oauth-authorization-server", document);
            let error = AuthorizationServerMetadata::discover(&origin)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("names the issuer"), "{error}");
        }
        let error = AuthorizationServerMetadata::discover("http://auth.example.com")
            .await
            .unwrap_err();
        assert!(matches!(error, Error::InvalidConfiguration(_)), "{error}");
    }

    #[tokio::test]
    async fn a_server_without_s256_is_refused() {
        let (stub, origin) = Stub::serve().await;
        let client = ClientMetadata::new("test", REDIRECT);
        for methods in [json!(null), json!([]), json!(["plain"])] {
            let changes = json!({"code_challenge_methods_supported": methods});
            let server = stub.metadata(&origin, changes).await;
            for error in [
                OAuth2Config::new(&server, "client", REDIRECT, "").unwrap_err(),
                OAuth2Config::register(&server, &client, "")
                    .await
                    .unwrap_err(),
            ] {
                assert!(error.to_string().contains("S256"), "{error}");
            }
        }
        assert!(stub.0.lock().unwrap().registrations.is_empty());
    }

    #[tokio::test]
    async fn a_configuration_keeps_the_promises_of_the_metadata() {
        let (stub, origin) = Stub::serve().await;
        let changes = json!({"authorization_response_iss_parameter_supported": true});
        let server = stub.metadata(&origin, changes).await;
        let client = ClientMetadata::new("test", REDIRECT);
        let config = OAuth2Config::register(&server, &client, "").await.unwrap();
        assert_eq!(config.issuer.as_ref(), Some(&origin));
        let error = sign_in(&OAuth2Client::new(config).unwrap())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no `iss`"), "{error}");
        assert!(stub.0.lock().unwrap().tokens.is_empty());
    }

    #[tokio::test]
    async fn a_client_uses_its_metadata_document_where_the_server_supports_it() {
        let (stub, origin) = Stub::serve().await;
        let document = "https://client.example.com/metadata.json";
        let client = ClientMetadata::new("test", REDIRECT)
            .with_client_id(document)
            .with_scopes(&["read".to_owned()]);

        let changes = json!({"client_id_metadata_document_supported": true});
        let server = stub.metadata(&origin, changes).await;
        let config = OAuth2Config::register(&server, &client, "").await.unwrap();
        assert_eq!(config.client_id, document);
        assert_eq!(config.scopes, ["read"]);
        assert!(stub.0.lock().unwrap().registrations.is_empty());

        // Dynamic registration is the fallback, without the client ID.
        let server = stub.metadata(&origin, json!({})).await;
        let config = OAuth2Config::register(&server, &client, "").await.unwrap();
        assert_eq!(config.client_id, "registered");
        assert_eq!(config.redirect_url, REDIRECT);
        assert_eq!(config.scopes, ["read"]);
        assert_eq!(
            stub.0.lock().unwrap().registrations,
            [json!({
                "client_name": "test",
                "redirect_uris": [REDIRECT],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "application_type": "native",
                "scope": "read",
            })]
        );

        let changes = json!({"registration_endpoint": null});
        let server = stub.metadata(&origin, changes).await;
        let error = OAuth2Config::register(&server, &client, "")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("pre-registered"), "{error}");
    }

    #[tokio::test]
    async fn registration_needs_https_and_the_requested_redirect() {
        let (stub, origin) = Stub::serve().await;
        let client = ClientMetadata::new("test", REDIRECT);
        let changes = json!({"registration_endpoint": "http://auth.example.com/register"});
        let server = stub.metadata(&origin, changes).await;
        let error = OAuth2Config::register(&server, &client, "")
            .await
            .unwrap_err();
        assert!(matches!(error, Error::InvalidConfiguration(_)), "{error}");

        let server = stub.metadata(&origin, json!({})).await;
        stub.0.lock().unwrap().registered =
            json!({"redirect_uris": ["https://other.example.com/callback"]});
        let error = OAuth2Config::register(&server, &client, "")
            .await
            .unwrap_err();
        assert!(error.to_string().contains(REDIRECT), "{error}");
    }

    #[tokio::test]
    async fn the_secret_goes_where_the_server_wants_it() {
        let (stub, origin) = Stub::serve().await;
        let client = ClientMetadata::new("test", REDIRECT);
        let basic = Some("Basic cmVnaXN0ZXJlZDpzZWNyZXQ=".to_owned());
        for (supported, method, in_header, in_body) in [
            (
                json!(["client_secret_basic"]),
                "client_secret_basic",
                &basic,
                false,
            ),
            (
                json!(["client_secret_post"]),
                "client_secret_post",
                &None,
                true,
            ),
            (json!(["none"]), "none", &None, false),
        ] {
            let changes = json!({"token_endpoint_auth_methods_supported": supported});
            let server = stub.metadata(&origin, changes).await;
            stub.0.lock().unwrap().registered =
                json!({"client_secret": "secret", "token_endpoint_auth_method": method});

            // A registered client asks for a method that the server has.
            let config = OAuth2Config::register(&server, &client, "").await.unwrap();
            assert!(!format!("{config:?}").contains("\"secret\""));
            sign_in(&OAuth2Client::new(config).unwrap()).await.unwrap();
            let requested = stub
                .0
                .lock()
                .unwrap()
                .registrations
                .last()
                .cloned()
                .unwrap();
            assert_eq!(requested["token_endpoint_auth_method"], method);
            let (authorization, form) = stub.last_token_request();
            assert_eq!(&authorization, in_header, "{method}");
            assert_eq!(form.contains_key("client_secret"), in_body, "{method}");

            // So does a pre-registered one.
            if method != "none" {
                let config = OAuth2Config::new(&server, "registered", REDIRECT, "").unwrap();
                let config = config.with_client_secret("secret");
                sign_in(&OAuth2Client::new(config).unwrap()).await.unwrap();
                let (authorization, form) = stub.last_token_request();
                assert_eq!(&authorization, in_header, "{method}");
                assert_eq!(form.contains_key("client_secret"), in_body, "{method}");
            }
        }
    }

    #[tokio::test]
    async fn credentials_follow_no_redirect() {
        let (stub, target) = Stub::serve().await;
        let moved = |path: &str| {
            let location = format!("{target}{path}");
            post(move || async move { Redirect::temporary(&location) })
        };
        let origin = listen(
            Router::new()
                .route("/token", moved("/token"))
                .route("/register", moved("/register")),
        )
        .await;
        let changes = json!({
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
        });
        let server = stub.metadata(&target, changes).await;
        let config = OAuth2Config::new(&server, "client", REDIRECT, "").unwrap();
        sign_in(&OAuth2Client::new(config).unwrap())
            .await
            .unwrap_err();
        let client = ClientMetadata::new("test", REDIRECT);
        OAuth2Config::register(&server, &client, "")
            .await
            .unwrap_err();

        let script = stub.0.lock().unwrap();
        assert!(script.tokens.is_empty());
        assert!(script.registrations.is_empty());
    }

    /// Keeps what the code under test logs.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_oauth_request_names_its_cause_and_not_its_url() {
        // The socket holds the port, and refuses each connection to it.
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed = socket.local_addr().unwrap();
        let cause = TcpStream::connect(closed).await.unwrap_err().to_string();
        let secret_url = |path| format!("http://user:url-secret@{closed}/{path}?key=query-secret");

        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let _guard = set_default(subscriber);

        let config = |origin: &str| OAuth2Config {
            token_url: secret_url("token"),
            ..unlisted(origin)
        };
        let unauthorized = post(async || StatusCode::UNAUTHORIZED);
        let origin = listen(Router::new().route("/mcp", unauthorized)).await;
        let connect = async |token| {
            let oauth = Arc::new(OAuth2Client::new(config(&origin)).unwrap());
            oauth.set_token(token).await.unwrap();
            Client::new("client", "1")
                .connect_http_with_oauth(format!("{origin}/mcp"), oauth)
                .await
                .unwrap_err()
        };
        let exchange = sign_in(&OAuth2Client::new(config(&origin)).unwrap()).await;
        let refresh = connect(expired("refresh")).await;
        let refused = connect(OAuth2Token {
            expires_at: None,
            ..expired("refresh")
        })
        .await;
        let (stub, server) = Stub::serve().await;
        let changes = json!({"registration_endpoint": secret_url("register")});
        let server = stub.metadata(&server, changes).await;
        let client = ClientMetadata::new("test", REDIRECT);
        let register = OAuth2Config::register(&server, &client, "").await;
        let discover = AuthorizationServerMetadata::discover(&format!("http://{closed}")).await;

        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let retry = log
            .lines()
            .find(|line| line.contains("The token refresh after an HTTP 401 failed"))
            .expect("a refresh after the refusal");
        for failure in [
            &exchange.unwrap_err().to_string(),
            &refresh.to_string(),
            &register.unwrap_err().to_string(),
            &discover.unwrap_err().to_string(),
            retry,
        ] {
            assert!(failure.contains(&cause), "{failure}");
            assert!(!failure.contains("-secret"), "{failure}");
        }
        for text in [&refused.to_string(), &log] {
            assert!(!text.contains("-secret"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_registration_response_has_a_size_limit() {
        let (stub, origin) = Stub::serve().await;
        let endpoint = format!("{origin}/register?key=query-secret");
        let changes = json!({"registration_endpoint": endpoint});
        let server = stub.metadata(&origin, changes).await;
        stub.0.lock().unwrap().registered = json!({"padding": "x".repeat(2 * 1024 * 1024)});
        let client = ClientMetadata::new("test", REDIRECT);
        let error = OAuth2Config::register(&server, &client, "")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("too large"), "{error}");
        assert!(!error.contains("query-secret"), "{error}");
    }

    #[tokio::test]
    async fn an_invalid_registration_response_keeps_its_secret() {
        let (stub, origin) = Stub::serve().await;
        let server = stub.metadata(&origin, json!({})).await;
        // The parser quotes a value of the wrong type.
        stub.0.lock().unwrap().registered = json!({"client_secret": 8_675_309});
        let client = ClientMetadata::new("test", REDIRECT);
        let error = OAuth2Config::register(&server, &client, "")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Invalid registration response"), "{error}");
        assert!(!error.contains("8675309"), "{error}");
    }

    #[tokio::test]
    async fn a_token_response_has_a_size_limit() {
        let padding = "x".repeat(2 * 1024 * 1024);
        let token = json!({"access_token": "token", "token_type": "Bearer", "padding": padding});
        let token = post(async move || Json(token.clone()));
        let origin = listen(Router::new().route("/token", token)).await;
        let config = OAuth2Config {
            token_url: format!("{origin}/token?key=query-secret"),
            ..unlisted(&origin)
        };
        let error = sign_in(&OAuth2Client::new(config).unwrap())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("too large"), "{error}");
        assert!(!error.contains("query-secret"), "{error}");
    }

    #[tokio::test]
    async fn a_code_exchange_has_a_deadline() {
        let origin =
            listen(Router::new().route("/token", post(|| async { pending::<StatusCode>().await })))
                .await;
        let config = OAuth2Config {
            client_id: "client".to_owned(),
            auth_url: format!("{origin}/authorize"),
            token_url: format!("{origin}/token"),
            redirect_url: REDIRECT.to_owned(),
            ..OAuth2Config::default()
        };
        let client = OAuth2Client::new(config)
            .unwrap()
            .with_request_timeout(Duration::from_millis(50));
        let error = sign_in(&client).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    /// A store that holds one token, and that refuses to save while the flag
    /// is set.
    #[derive(Default)]
    struct OneToken(Mutex<Option<OAuth2Token>>, AtomicBool);

    #[async_trait]
    impl TokenStore for OneToken {
        async fn lock(&self) -> Result<TokenStoreGuard> {
            Ok(Box::new(()))
        }

        async fn load(&self) -> Result<Option<OAuth2Token>> {
            Ok(self.0.lock().unwrap().clone())
        }

        async fn save(&self, _previous: &OAuth2Token, token: &OAuth2Token) -> Result<()> {
            if self.1.load(Ordering::SeqCst) {
                return Err(Error::Transport("the disk is full".to_owned()));
            }
            *self.0.lock().unwrap() = Some(token.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_new_flow_replaces_the_stored_token() {
        let (stub, origin) = Stub::serve().await;
        let server = stub.metadata(&origin, json!({})).await;
        let config = OAuth2Config::new(&server, "client", REDIRECT, "").unwrap();
        let store = Arc::new(OneToken::default());
        let client = OAuth2Client::new(config)
            .unwrap()
            .with_token_store(Arc::clone(&store) as Arc<dyn TokenStore>);

        // The owner of the store creates the credential.
        sign_in(&client).await.unwrap();
        assert!(store.0.lock().unwrap().is_none());
        *store.0.lock().unwrap() = client.current_token().await;

        // Otherwise the next refresh would go back to the first token.
        sign_in(&client).await.unwrap();
        client.refresh_access_token().await.unwrap();
        let (_, form) = stub.last_token_request();
        assert_eq!(form["refresh_token"], "refresh-2");
    }

    /// A store whose lock another process holds until it gives a permit.
    struct Held(OneToken, Semaphore);

    #[async_trait]
    impl TokenStore for Held {
        async fn lock(&self) -> Result<TokenStoreGuard> {
            self.1.acquire().await.unwrap().forget();
            self.0.lock().await
        }

        async fn load(&self) -> Result<Option<OAuth2Token>> {
            self.0.load().await
        }

        async fn save(&self, previous: &OAuth2Token, token: &OAuth2Token) -> Result<()> {
            self.0.save(previous, token).await
        }
    }

    #[tokio::test]
    async fn an_abandoned_flow_keeps_its_new_grant() {
        let (stub, origin) = Stub::serve().await;
        let store = Arc::new(Held(OneToken::default(), Semaphore::new(0)));
        *store.0.0.lock().unwrap() = Some(expired("old"));
        let client = OAuth2Client::new(unlisted(&origin))
            .unwrap()
            .with_token_store(Arc::clone(&store) as Arc<dyn TokenStore>);

        // The caller leaves while the new token waits for the store.
        let mut flow = Box::pin(sign_in(&client));
        while client.current_token().await.is_none() {
            assert!(timeout(Duration::from_millis(5), &mut flow).await.is_err());
        }
        drop(flow);

        store.1.add_permits(1);
        client.refresh_access_token().await.unwrap();
        let (_, form) = stub.last_token_request();
        assert_eq!(form["refresh_token"], "refresh-1");
    }

    /// The configuration of a client whose server at `origin` publishes no
    /// metadata.
    fn unlisted(origin: &str) -> OAuth2Config {
        OAuth2Config {
            client_id: "client".to_owned(),
            auth_url: format!("{origin}/authorize"),
            token_url: format!("{origin}/token"),
            redirect_url: REDIRECT.to_owned(),
            ..OAuth2Config::default()
        }
    }

    /// An expired token, which `refresh_token` can replace.
    fn expired(refresh_token: &str) -> OAuth2Token {
        OAuth2Token {
            access_token: format!("access of {refresh_token}"),
            refresh_token: Some(refresh_token.to_owned()),
            expires_in: None,
            expires_at: Some(Instant::now()),
            issuer: None,
        }
    }

    #[tokio::test]
    async fn an_abandoned_refresh_keeps_the_new_refresh_token() {
        let gate = Arc::new(Semaphore::new(0));
        let (seen, mut requests) = mpsc::unbounded_channel();
        let token = {
            let gate = Arc::clone(&gate);
            async move |Form(form): Form<HashMap<String, String>>| {
                seen.send(form["refresh_token"].clone()).unwrap();
                gate.acquire().await.unwrap().forget();
                Json(json!({
                    "access_token": "new", "token_type": "Bearer",
                    "refresh_token": "second", "expires_in": 3600
                }))
            }
        };
        let origin = listen(Router::new().route("/token", post(token))).await;
        let client = Arc::new(OAuth2Client::new(unlisted(&origin)).unwrap());
        client.set_token(expired("first")).await.unwrap();

        // The caller leaves after the server has used the refresh token.
        let caller = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.get_valid_token().await }
        });
        assert_eq!(requests.recv().await.as_deref(), Some("first"));
        caller.abort();
        caller.await.unwrap_err();
        gate.add_permits(1);

        let token = timeout(Duration::from_secs(5), client.get_valid_token()).await;
        assert_eq!(token.expect("a prompt token").unwrap(), "new");
        let current = client.current_token().await.unwrap();
        assert_eq!(current.refresh_token.as_deref(), Some("second"));
        assert!(requests.try_recv().is_err(), "one refresh is enough");
    }

    #[tokio::test]
    async fn a_token_can_last_longer_than_the_clock() {
        let token = async || {
            Json(json!({
                "access_token": "new", "token_type": "Bearer", "expires_in": u64::MAX
            }))
        };
        let origin = listen(Router::new().route("/token", post(token))).await;
        let client = OAuth2Client::new(unlisted(&origin)).unwrap();
        client.set_token(expired("first")).await.unwrap();
        assert_eq!(client.get_valid_token().await.unwrap(), "new");
        assert_eq!(client.get_valid_token().await.unwrap(), "new");
    }

    #[tokio::test]
    async fn a_token_that_the_store_refused_is_saved_before_the_next_refresh() {
        let (stub, origin) = Stub::serve().await;
        let store = Arc::new(OneToken::default());
        let client = OAuth2Client::new(unlisted(&origin))
            .unwrap()
            .with_token_store(Arc::clone(&store) as Arc<dyn TokenStore>);
        *store.0.lock().unwrap() = Some(expired("refresh-0"));
        let used = || stub.last_token_request().1["refresh_token"].clone();
        let refuse = |refuses| store.1.store(refuses, Ordering::SeqCst);

        refuse(true);
        client.refresh_access_token().await.unwrap();
        assert_eq!(used(), "refresh-0");
        client.refresh_access_token().await.unwrap();
        assert_eq!(used(), "refresh-1");
        refuse(false);
        client.refresh_access_token().await.unwrap();
        assert_eq!(used(), "refresh-2");
        let stored = store.0.lock().unwrap().clone().unwrap();
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh-3"));

        // A token of another holder is newer than what the store refused.
        refuse(true);
        client.refresh_access_token().await.unwrap();
        *store.0.lock().unwrap() = Some(expired("other"));
        refuse(false);
        client.refresh_access_token().await.unwrap();
        assert_eq!(used(), "other");
    }

    #[tokio::test]
    async fn a_client_without_a_token_learns_what_the_server_needs() {
        let (_stub, origin) = Stub::serve().await;
        let oauth = Arc::new(OAuth2Client::new(unlisted(&origin)).unwrap());
        let error = Client::new("client", "1")
            .connect_http_with_oauth(format!("{origin}/mcp"), oauth)
            .await
            .unwrap_err();
        let Error::AuthorizationFailed {
            challenge: Some(challenge),
            ..
        } = error
        else {
            panic!("expected a challenge, got {error:?}");
        };
        assert_eq!(challenge.scopes, ["basic"]);
    }

    #[tokio::test]
    async fn a_token_does_not_go_to_a_remote_host_in_clear_text() {
        let oauth = Arc::new(OAuth2Client::new(unlisted("https://auth.example.com")).unwrap());
        // A documentation address, where nobody answers.
        let mut client = Client::new("client", "1");
        let connect = client.connect_http_with_oauth("http://192.0.2.1/mcp", oauth);
        let error = timeout(Duration::from_secs(5), connect)
            .await
            .expect("no request")
            .unwrap_err();
        assert!(matches!(error, Error::InvalidConfiguration(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_flow_ends_at_the_authorization_server_where_it_began() {
        let (stub, origin) = Stub::serve().await;
        let client = |issuer: &str| {
            OAuth2Client::new(OAuth2Config {
                issuer: Some(issuer.to_owned()),
                ..unlisted(&origin)
            })
            .unwrap()
        };
        let flow = client("https://honest.example.com").begin_authorization();
        let callback = grant(flow.auth_url()).parse().unwrap();
        let error = client("https://other.example.com")
            .exchange_code(flow, callback)
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::AuthorizationFailed { .. }),
            "{error:?}"
        );
        assert!(stub.0.lock().unwrap().tokens.is_empty());
    }

    #[tokio::test]
    async fn a_client_without_an_issuer_learns_which_one_to_set() {
        let client = OAuth2Client::new(unlisted("https://auth.example.com")).unwrap();
        let flow = client.begin_authorization();
        let redirect = format!("{}&iss=https://auth.example.com", grant(flow.auth_url()));
        let callback: AuthorizationCallback = redirect.parse().unwrap();
        assert_eq!(callback.issuer(), Some("https://auth.example.com"));
        let error = client.exchange_code(flow, callback).await.unwrap_err();
        assert!(matches!(error, Error::InvalidConfiguration(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_metadata_document_needs_an_https_url_with_a_path() {
        let (stub, origin) = Stub::serve().await;
        let changes = json!({"client_id_metadata_document_supported": true});
        let server = stub.metadata(&origin, changes).await;
        for document in [
            "http://client.example.com/metadata.json",
            "https://client.example.com",
            "https://client.example.com/",
            "client",
        ] {
            let client = ClientMetadata::new("test", REDIRECT).with_client_id(document);
            let error = OAuth2Config::register(&server, &client, "")
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::InvalidConfiguration(_)),
                "{document}: {error:?}"
            );
        }
    }
}
