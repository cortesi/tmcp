//! The HTTP server: its cross-origin policy, its router, and the choice of
//! the era that serves each message.
//!
//! The body of a POST decides its era. A request whose `_meta` names a
//! protocol version is modern, and [`super::modern`] serves it on its own.
//! The rest is the traffic of the sessions in [`super::legacy::server`].

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header, request::Parts},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::post,
};
use tmcp::{
    Server, ServerHandle,
    schema::{Era, JSONRPCMessage, ProtocolVersion, SupportedProtocolVersions},
    transport::NotificationFanout,
};
use tokio::{join, net::TcpListener};
use tokio_util::sync::CancellationToken;
use tower_http::cors::{AllowHeaders, Any, CorsLayer};
use tracing::{debug, error};

use super::{
    headers::{PROTOCOL_VERSION, SESSION_ID},
    legacy::server::LegacySessions,
    modern::{ModernRequests, refuse},
    validation::{
        AllowedHosts, parse_jsonrpc_body, read_json_body, request_host, validate_json_content_type,
        validate_origin,
    },
};

/// Cross-origin policy for the HTTP transport.
///
/// Drives both the CORS response headers and Origin header validation.
#[derive(Debug, Clone, Default)]
pub enum CorsPolicy {
    /// Reject cross-origin browser requests: when an Origin header is
    /// present it must match the request Host. No CORS headers are emitted.
    #[default]
    SameOrigin,
    /// Allow requests from any origin.
    Permissive,
    /// Allow only the listed origins (exact match, e.g.
    /// `https://app.example.com`).
    AllowList(Vec<String>),
}

impl CorsPolicy {
    /// Build the CORS layer matching this policy, if one is needed.
    ///
    /// The layer names the allowed headers: browsers do not apply a wildcard
    /// to `Authorization`.
    fn layer(&self) -> Option<CorsLayer> {
        let layer = match self {
            Self::SameOrigin => return None,
            Self::Permissive => CorsLayer::permissive(),
            Self::AllowList(origins) => {
                let origins: Vec<HeaderValue> = origins
                    .iter()
                    .filter_map(|origin| HeaderValue::from_str(origin).ok())
                    .collect();
                CorsLayer::new()
                    .allow_origin(origins)
                    .allow_methods(Any)
                    .expose_headers([
                        header::WWW_AUTHENTICATE,
                        HeaderName::from_static("mcp-session-id"),
                        HeaderName::from_static("mcp-protocol-version"),
                    ])
            }
        };
        Some(layer.allow_headers(AllowHeaders::mirror_request()))
    }
}

/// The settings of an HTTP server.
pub struct HttpConfig {
    /// Cross-origin policy for the MCP routes.
    pub cors: CorsPolicy,
    /// The `Host` names that the server accepts beside those of its address.
    pub allowed_hosts: Vec<String>,
    /// How often a silent SSE stream sends a keep-alive.
    pub keep_alive: Duration,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            cors: CorsPolicy::default(),
            allowed_hosts: Vec::new(),
            keep_alive: Duration::from_secs(15),
        }
    }
}

/// An MCP server exposed over streamable HTTP.
#[derive(Clone)]
pub struct HttpServer {
    /// The protocol versions of the server.
    versions: SupportedProtocolVersions,
    /// Serves modern requests, unless the server has no modern version.
    modern: Option<ModernRequests>,
    /// Serves legacy sessions, unless the server has no legacy version.
    legacy: Option<LegacySessions>,
    /// Stops the listener, the requests, and the sessions.
    shutdown: CancellationToken,
    /// Cross-origin policy applied to all MCP requests.
    cors: Arc<CorsPolicy>,
    /// The `Host` names of the MCP requests that the server accepts.
    allowed_hosts: Arc<AllowedHosts>,
}

/// Routers returned when embedding tmcp HTTP handlers into another Axum app.
pub struct EmbeddedHttpRoutes {
    /// Router containing only the MCP endpoint handlers.
    pub(crate) mcp_router: Router,
    /// Auxiliary top-level routes that must be merged at the application root.
    pub(crate) aux_routes: Router,
}

impl HttpServer {
    /// Create an HTTP server for `server`, with one handler for each legacy
    /// session and one for all modern requests. `loopback` says that only
    /// this host can connect to the server.
    pub fn new(server: Server, config: HttpConfig, loopback: bool) -> Self {
        let versions = server.protocol_versions().clone();
        let shutdown = CancellationToken::new();
        let modern = versions
            .supports_era(Era::Modern)
            .then(|| ModernRequests::new(&server, config.keep_alive));
        let legacy = versions
            .supports_era(Era::Legacy)
            .then(|| LegacySessions::new(server, shutdown.clone(), config.keep_alive));
        Self {
            versions,
            modern,
            legacy,
            shutdown,
            cors: Arc::new(config.cors),
            allowed_hosts: Arc::new(AllowedHosts::new(loopback, config.allowed_hosts)),
        }
    }

    /// Build the MCP routers mounted at `mcp_route_path`.
    pub fn routes(
        &self,
        mcp_route_path: &str,
        middleware: Option<Box<dyn FnOnce(Router) -> Router + Send>>,
        routes: Option<Router>,
    ) -> EmbeddedHttpRoutes {
        // Only sessions have GET and DELETE.
        let mut endpoint = post(handle_post);
        if let Some(legacy) = &self.legacy {
            let (streams, endings) = (legacy.clone(), legacy.clone());
            endpoint = endpoint
                .get(async move |parts: Parts| streams.get(&parts))
                .delete(async move |parts: Parts| endings.delete(&parts));
        }
        let mut mcp_router = Router::new()
            .route(mcp_route_path, endpoint)
            .layer(from_fn_with_state(self.clone(), admit))
            .with_state(self.clone());
        if let Some(transform) = middleware {
            mcp_router = transform(mcp_router);
        }
        let mut aux_routes = routes.unwrap_or_else(Router::new);
        if let Some(cors_layer) = self.cors.layer() {
            mcp_router = mcp_router.layer(cors_layer.clone());
            aux_routes = aux_routes.layer(cors_layer);
        }

        EmbeddedHttpRoutes {
            mcp_router,
            aux_routes,
        }
    }

    /// Serve `router` on `listener`, and return the handle of the server.
    pub fn serve(self, listener: TcpListener, router: Router) -> ServerHandle {
        let shutdown = self.shutdown.clone().cancelled_owned();
        self.run(async {
            if let Err(e) = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await
            {
                error!("HTTP server error: {}", e);
            }
        })
    }

    /// Return the handle of a server that a host application serves.
    pub fn embed(self) -> ServerHandle {
        self.run(async {})
    }

    /// Run `listener` until it ends and the shutdown is complete. A listener
    /// ends when every open response has ended, so the two run together.
    fn run(self, listener: impl Future<Output = ()> + Send + 'static) -> ServerHandle {
        let shutdown = self.shutdown.clone();
        let server = self.clone();
        let task = tokio::spawn(async move {
            join!(listener, async {
                server.shutdown.cancelled().await;
                join!(
                    async {
                        if let Some(modern) = &server.modern {
                            modern.shutdown().await;
                        }
                    },
                    async {
                        if let Some(legacy) = &server.legacy {
                            legacy.shutdown().await;
                        }
                    }
                );
            });
        });
        ServerHandle::listener(task, shutdown, self.notification_fanout())
    }

    /// Closure that sends a server notification to every legacy session and
    /// to the modern subscriptions.
    fn notification_fanout(self) -> NotificationFanout {
        Box::new(move |notification| {
            if let Some(legacy) = &self.legacy {
                legacy.notify(notification);
            }
            if let Some(modern) = &self.modern {
                modern.notify(notification);
            }
        })
    }

    /// Serve one POSTed message in the era that its body decides.
    async fn route(&self, parts: Parts, message: JSONRPCMessage) -> Response {
        if let Some(modern) = &self.modern
            && let JSONRPCMessage::Request(request) = &message
            && let Some(routed) = modern.route(request)
        {
            return modern.post(parts, request.clone(), routed).await;
        }
        match &self.legacy {
            Some(legacy) if self.modern.is_none() || in_session(&parts.headers, &message) => {
                legacy.post(parts, message).await
            }
            _ => refuse(&self.versions, &message),
        }
    }
}

/// Return whether a message without modern `_meta` is the traffic of a
/// legacy session, and not a modern request that lacks its fields.
fn in_session(headers: &HeaderMap, message: &JSONRPCMessage) -> bool {
    if matches!(message, JSONRPCMessage::Request(request) if request.request.method == "initialize")
    {
        return true;
    }
    headers.contains_key(SESSION_ID)
        && headers.get(PROTOCOL_VERSION).is_none_or(|version| {
            version
                .to_str()
                .is_ok_and(|version| ProtocolVersion::from(version).era() == Era::Legacy)
        })
}

/// Pass on an MCP request that may reach the server: a stopped server takes
/// none, and a web page of another site must not send one.
async fn admit(State(server): State<HttpServer>, request: Request, next: Next) -> Response {
    if server.shutdown.is_cancelled() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let host = request_host(&request);
    if !server.allowed_hosts.allows(host.as_ref()) {
        return (StatusCode::FORBIDDEN, "Invalid Host").into_response();
    }
    if let Err(response) = validate_origin(request.headers(), host.as_ref(), &server.cors) {
        return *response;
    }
    next.run(request).await
}

/// Handle a POSTed JSON-RPC message.
async fn handle_post(State(server): State<HttpServer>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(response) = validate_json_content_type(&parts.headers) {
        return *response;
    }
    let body = match read_json_body(body).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let message = match parse_jsonrpc_body(&body) {
        Ok(message) => message,
        Err(response) => return *response,
    };
    debug!("HTTP server received POST {}", message.summary());
    server.route(parts, message).await
}
