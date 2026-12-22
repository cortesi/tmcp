//! The HTTP builder of a server, and the extension of [`Server`] that starts
//! it.

use std::time::Duration;

use axum::Router;
use tmcp::{Error, Result, Server, ServerHandle};
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::{
    auth::server::{AuthConfig, BearerAuthLayer, protected_resource_handler},
    http::{
        CorsPolicy, EmbeddedHandle, EmbeddedHttpRoutes, HttpConfig, HttpServer,
        normalize_endpoint_path,
    },
};

/// Serves a [`Server`] over the streamable HTTP transport.
pub trait ServerHttpExt {
    /// Configure an HTTP server. [`HttpBuilder::serve`] starts it on an address
    /// of its own, and [`HttpBuilder::into_router`] embeds it into an Axum
    /// application.
    fn http(self) -> HttpBuilder;

    /// Serve HTTP connections on `addr` with the default settings, as
    /// `http().serve(addr)`.
    fn serve_http(self, addr: impl AsRef<str>)
    -> impl Future<Output = Result<ServerHandle>> + Send;
}

impl ServerHttpExt for Server {
    fn http(self) -> HttpBuilder {
        HttpBuilder {
            server: self,
            endpoint_path: "/".to_string(),
            middleware: None,
            routes: None,
            auth: None,
            config: HttpConfig::default(),
        }
    }

    fn serve_http(
        self,
        addr: impl AsRef<str>,
    ) -> impl Future<Output = Result<ServerHandle>> + Send {
        let addr = addr.as_ref().to_owned();
        self.http().serve(addr)
    }
}

/// Builder that configures and serves the HTTP transport.
pub struct HttpBuilder {
    /// Server to serve.
    server: Server,
    /// Public endpoint path where MCP is served.
    endpoint_path: String,
    /// The middleware around the MCP routes.
    middleware: Option<Box<dyn FnOnce(Router) -> Router + Send>>,
    /// Additional routes merged outside the middleware scope.
    routes: Option<Router>,
    /// Authorization of the MCP routes.
    auth: Option<AuthConfig>,
    /// Settings of the MCP routes.
    config: HttpConfig,
}

/// Result of embedding tmcp HTTP routes into an existing Axum application.
pub struct EmbeddedHttpServer {
    /// Router containing the mounted MCP handlers and any auxiliary routes.
    ///
    /// Merge this router into the host application at the root.
    pub router: Router,
    /// Handle that stops the endpoint. Stop it before you wait for a graceful
    /// shutdown of the host: that ends the open subscriptions and sessions,
    /// which the host would otherwise wait for.
    pub handle: EmbeddedHandle,
}

impl HttpBuilder {
    /// Set how often a silent SSE stream sends a keep-alive comment. The
    /// default is 15 seconds.
    ///
    /// The comments stop a proxy from closing a quiet stream. They also find
    /// a client that is gone without closing its connection, which cancels
    /// its modern request.
    pub fn with_keep_alive(mut self, interval: Duration) -> Self {
        self.config.keep_alive = interval;
        self
    }

    /// Accept MCP requests for these hosts, each a name such as
    /// `mcp.example.com`, with a port to accept only that port.
    ///
    /// A server that listens on a loopback address accepts only the loopback
    /// names `localhost`, `127.0.0.1` and `[::1]` in the `Host` header, so
    /// that a web page cannot reach it under a name of its own. Behind a
    /// proxy that keeps the public `Host`, list the public name here. A
    /// server on another address, or embedded in a host application, accepts
    /// every host until this method lists some. Any other host gets a 403.
    pub fn with_allowed_hosts(
        mut self,
        hosts: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.config
            .allowed_hosts
            .extend(hosts.into_iter().map(Into::into));
        self
    }

    /// Override the public endpoint path where the MCP handlers are mounted.
    pub fn with_endpoint_path(mut self, endpoint_path: impl Into<String>) -> Self {
        self.endpoint_path = normalize_endpoint_path(endpoint_path);
        self
    }

    /// Wrap the MCP routes in `middleware`. A later call wraps the middleware
    /// of the earlier ones.
    pub fn with_middleware<G>(mut self, middleware: G) -> Self
    where
        G: FnOnce(Router) -> Router + Send + 'static,
    {
        self.middleware = Some(match self.middleware.take() {
            Some(previous) => Box::new(move |router| middleware(previous(router))),
            None => Box::new(middleware),
        });
        self
    }

    /// Merge additional routes that bypass the configured middleware.
    pub fn with_routes(mut self, routes: Router) -> Self {
        self.routes = Some(match self.routes.take() {
            Some(existing) => existing.merge(routes),
            None => routes,
        });
        self
    }

    /// Set the cross-origin policy for the MCP routes.
    ///
    /// The default is [`CorsPolicy::SameOrigin`], which rejects cross-origin
    /// browser requests and emits no CORS headers.
    pub fn with_cors(mut self, cors: CorsPolicy) -> Self {
        self.config.cors = cors;
        self
    }

    /// Protect the MCP routes with bearer-token auth and expose PRM discovery
    /// routes, both for the endpoint path of this builder.
    ///
    /// A request passes the authorization before any middleware of the
    /// builder, whichever is configured first.
    pub fn with_auth(mut self, config: &AuthConfig) -> Self {
        self.auth = Some(config.clone());
        self
    }

    /// Bind `addr`, such as `127.0.0.1:8080`, and start serving.
    pub async fn serve(self, addr: impl AsRef<str> + Send) -> Result<ServerHandle> {
        let addr = addr.as_ref();
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| Error::Transport(format!("Failed to bind to {addr}: {e}")))?;
        let bound_addr = listener
            .local_addr()
            .map_err(|e| Error::Transport(format!("Failed to get local address: {e}")))?;
        info!("HTTP server listening on {bound_addr}");

        let loopback = bound_addr.ip().to_canonical().is_loopback();
        if !loopback && self.config.allowed_hosts.is_empty() {
            warn!(
                "HTTP server on {bound_addr} accepts every Host header, so a web page can reach it \
                 under a name of its own; list the names of the server with with_allowed_hosts"
            );
        }
        let endpoint_path = self.endpoint_path.clone();
        let (http, routes) = self.build(&endpoint_path, loopback);
        let mut handle = http.serve(listener, routes.mcp_router.merge(routes.aux_routes));
        handle.set_http_endpoint(Some(bound_addr.to_string()), endpoint_path);
        Ok(handle)
    }

    /// Build a router that serves the endpoint in an existing Axum
    /// application. Call this in a Tokio runtime.
    pub fn into_router(self) -> EmbeddedHttpServer {
        let endpoint_path = self.endpoint_path.clone();
        let (http, routes) = self.build("/", false);
        let (mcp_router, handle) = http.embed(routes.mcp_router);
        let router = if endpoint_path == "/" {
            mcp_router
        } else {
            Router::new().nest(&endpoint_path, mcp_router)
        };
        EmbeddedHttpServer {
            router: router.merge(routes.aux_routes),
            handle,
        }
    }

    /// Create the server and its routes, with the MCP endpoint at
    /// `mcp_route_path`.
    fn build(mut self, mcp_route_path: &str, loopback: bool) -> (HttpServer, EmbeddedHttpRoutes) {
        if let Some(config) = self.auth.take() {
            // The last layer is the outermost one.
            let layer = BearerAuthLayer::new(&config, &self.endpoint_path);
            let metadata = protected_resource_handler(&config, &self.endpoint_path);
            self = self
                .with_middleware(|router| router.layer(layer))
                .with_routes(metadata);
        }
        let http = HttpServer::new(self.server, self.config, loopback);
        let routes = http.routes(mcp_route_path, self.middleware, self.routes);
        (http, routes)
    }
}
