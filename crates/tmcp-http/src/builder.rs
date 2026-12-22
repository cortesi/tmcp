//! The HTTP builder of a server, and the extension of [`Server`] that starts
//! it.

use std::time::Duration;

use axum::Router;
use tmcp::{Error, Result, Server, ServerHandle};
use tokio::net::TcpListener;
use tracing::info;

use crate::{
    auth::server::{AuthConfig, BearerAuthLayer, protected_resource_handler},
    http::{CorsPolicy, EmbeddedHttpRoutes, HttpConfig, HttpServer, normalize_endpoint_path},
};

/// Serves a [`Server`] over the streamable HTTP transport.
pub trait ServerHttpExt {
    /// Configure an HTTP server bound to the provided address.
    ///
    /// Returns an [`HttpBuilder`] for further configuration; call
    /// [`HttpBuilder::serve`] to start serving.
    fn http(self, addr: impl AsRef<str>) -> HttpBuilder;

    /// Configure an HTTP server for embedding into an existing Axum
    /// application.
    fn http_embed(self) -> HttpBuilder;

    /// Serve HTTP connections, and return a [`ServerHandle`] that stops the
    /// server.
    fn serve_http(self, addr: impl AsRef<str>)
    -> impl Future<Output = Result<ServerHandle>> + Send;
}

impl ServerHttpExt for Server {
    fn http(self, addr: impl AsRef<str>) -> HttpBuilder {
        HttpBuilder::new(self, Some(addr.as_ref().to_string()))
    }

    fn http_embed(self) -> HttpBuilder {
        HttpBuilder::new(self, None)
    }

    fn serve_http(
        self,
        addr: impl AsRef<str>,
    ) -> impl Future<Output = Result<ServerHandle>> + Send {
        let builder = self.http(addr);
        builder.serve()
    }
}

/// Builder that configures and serves the HTTP transport.
pub struct HttpBuilder {
    /// Server to serve.
    server: Server,
    /// Bind address for the HTTP listener.
    bind_addr: Option<String>,
    /// Public endpoint path where MCP is served.
    endpoint_path: String,
    /// Transformation applied to the MCP routes after state is attached.
    middleware: Option<Box<dyn FnOnce(Router) -> Router + Send>>,
    /// Additional routes merged outside the middleware scope.
    routes: Option<Router>,
    /// Settings of the MCP routes.
    config: HttpConfig,
}

/// Result of embedding tmcp HTTP routes into an existing Axum application.
pub struct EmbeddedHttpServer {
    /// Router containing the mounted MCP handlers and any auxiliary routes.
    ///
    /// Merge this router into the host application at the root.
    pub router: Router,
    /// Live tmcp server handle that must be shut down with the host
    /// application. Stop it before you wait for a graceful shutdown of the
    /// host: that ends the open subscriptions and sessions, which the host
    /// would otherwise wait for.
    pub handle: ServerHandle,
}

impl HttpBuilder {
    /// Create a builder for a server, with an optional bind address.
    fn new(server: Server, bind_addr: Option<String>) -> Self {
        Self {
            server,
            bind_addr,
            endpoint_path: "/".to_string(),
            middleware: None,
            routes: None,
            config: HttpConfig::default(),
        }
    }

    /// Set how often a silent modern response stream sends a keep-alive
    /// comment. The default is 15 seconds.
    ///
    /// The comments stop a proxy from closing a quiet stream. They also find
    /// a client that is gone without closing its connection, which cancels
    /// its request.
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

    /// Wrap the MCP routes in middleware after state has been attached.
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
    /// routes.
    pub fn with_auth(self, config: &AuthConfig) -> Self {
        let middleware = BearerAuthLayer::new(config);
        self.with_endpoint_path(&config.endpoint_path)
            .with_middleware(|router| router.layer(middleware))
            .with_routes(protected_resource_handler(config))
    }

    /// Start serving the configured HTTP transport.
    pub async fn serve(self) -> Result<ServerHandle> {
        let bind_addr = self.bind_addr.clone().ok_or_else(|| {
            Error::InvalidConfiguration(
                "HTTP embed builders do not have a bind address; call into_router()".to_string(),
            )
        })?;

        let listener = TcpListener::bind(&bind_addr)
            .await
            .map_err(|e| Error::Transport(format!("Failed to bind to {bind_addr}: {e}")))?;
        let bound_addr = listener
            .local_addr()
            .map_err(|e| Error::Transport(format!("Failed to get local address: {e}")))?;
        info!("HTTP server listening on {bound_addr}");

        let loopback = bound_addr.ip().to_canonical().is_loopback();
        let http = HttpServer::new(self.server, self.config, loopback);
        let EmbeddedHttpRoutes {
            mcp_router,
            aux_routes,
        } = http.routes(&self.endpoint_path, self.middleware, self.routes);
        let mut handle = http.serve(listener, mcp_router.merge(aux_routes));
        handle.set_http_endpoint(Some(bound_addr.to_string()), self.endpoint_path);
        Ok(handle)
    }

    /// Build tmcp HTTP routers for embedding into an existing Axum application.
    pub async fn into_router(self) -> Result<EmbeddedHttpServer> {
        let endpoint_path = self.endpoint_path;

        let http = HttpServer::new(self.server, self.config, false);
        let EmbeddedHttpRoutes {
            mcp_router,
            aux_routes,
        } = http.routes("/", self.middleware, self.routes);
        let router = mount_embedded_router(&endpoint_path, mcp_router, aux_routes);

        let mut handle = http.embed();
        handle.set_http_endpoint(None, endpoint_path);
        Ok(EmbeddedHttpServer { router, handle })
    }
}

/// Return an embedded router mounted at the configured endpoint path.
fn mount_embedded_router(endpoint_path: &str, mcp_router: Router, aux_routes: Router) -> Router {
    let endpoint_path = normalize_endpoint_path(endpoint_path);
    if endpoint_path == "/" {
        mcp_router.merge(aux_routes)
    } else {
        Router::new()
            .nest(&endpoint_path, mcp_router)
            .merge(aux_routes)
    }
}
