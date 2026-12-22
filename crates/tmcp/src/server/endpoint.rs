//! The endpoint of modern requests that each arrive on their own, such as the
//! POST requests of the HTTP transport.

use std::{collections::HashMap, sync::Arc};

use futures::FutureExt;
use http::Extensions;
use serde_json::Value;
use tokio::{
    sync::{OnceCell, RwLock, mpsc},
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use super::{
    RequestPrincipal, Server,
    connection::STOP_GRACE,
    dispatch::{Audience, Shared, caught, dispatch},
    scope::Outlet,
};
use crate::{
    Error, Result, ServerCtx, ServerHandler,
    context::ClientPeer,
    era::{self, RequestContext},
    jsonrpc::jsonrpc_response_in,
    schema::{
        Era, HeaderParam, JSONRPCRequest, JSONRPCResponse, ServerNotification,
        SupportedProtocolVersions,
    },
};

/// The most `tools/list` pages that the endpoint reads to find a tool.
const MAX_TOOL_PAGES: usize = 64;

/// The remote address that `on_connect` sees: the endpoint has no single
/// client.
const REMOTE_ADDR: &str = "http";

/// The decoded `Mcp-Param-*` headers of a modern HTTP request, keyed by the
/// lowercase name portion.
///
/// The endpoint checks them against the `x-mcp-header` annotations of the
/// called tool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamHeaders(pub HashMap<String, String>);

/// One modern request for a [`ModernEndpoint`].
pub struct ModernRequest {
    /// The request.
    pub request: JSONRPCRequest,
    /// Its protocol context, from [`ModernEndpoint::route`].
    pub context: RequestContext,
    /// The authenticated principal that sent it.
    pub principal: Option<RequestPrincipal>,
    /// The headers that mirror the parameters of a tool call.
    pub param_headers: ParamHeaders,
    /// The transport extensions of the request.
    pub extensions: Extensions,
    /// Cancels the request, as when the client closes its response stream.
    pub cancel: CancellationToken,
    /// Receives the notifications of the request, in order, before its
    /// response: progress, log messages, and those of a subscription, which
    /// start with the acknowledgment.
    pub notifications: mpsc::Sender<ServerNotification>,
}

/// The endpoint of a server that serves modern requests.
///
/// One handler instance serves every request, and its held handlers and
/// subscriptions span the requests. The first request creates the handler and
/// calls its `on_connect`; [`Self::shutdown`] calls its `on_shutdown`.
pub struct ModernEndpoint {
    /// The server that creates the handler.
    server: Server,
    /// The handler that serves every request, once `on_connect` succeeded.
    handler: OnceCell<Arc<dyn ServerHandler>>,
    /// The state that the requests share.
    shared: Arc<Shared>,
    /// Read-locked by each request that is being served.
    active: RwLock<()>,
    /// Set when the endpoint has shut down.
    stopped: OnceCell<()>,
}

impl ModernEndpoint {
    /// Create an endpoint of `server`.
    pub fn new(server: &Server) -> Self {
        Self {
            server: server.clone(),
            handler: OnceCell::new(),
            shared: Shared::new(server, Audience::Endpoint),
            active: RwLock::new(()),
            stopped: OnceCell::new(),
        }
    }

    /// Return the protocol versions of the endpoint.
    pub fn versions(&self) -> &SupportedProtocolVersions {
        &self.shared.versions
    }

    /// Route a request: `None` for a legacy request, and else the context of
    /// a modern request or the error that answers it.
    pub fn route(&self, request: &JSONRPCRequest) -> Option<Result<RequestContext>> {
        era::modern_context(request, self.versions())
    }

    /// Send a server-wide notification to the subscriptions that asked for
    /// its kind.
    pub fn notify(&self, notification: &ServerNotification) {
        if let Err(error) = self.shared.announce(notification) {
            error!("Failed to send server notification: {error}");
        }
    }

    /// Serve one modern request.
    pub async fn serve(&self, request: ModernRequest) -> JSONRPCResponse {
        let id = request.request.id.clone();
        let _active = self.active.read().await;
        let closed = &self.shared.closed;
        let result = if closed.is_cancelled() {
            Err(Error::ConnectionClosed)
        } else {
            tokio::select! {
                result = caught(self.answer(request)) => result,
                () = closed.cancelled().then(|()| sleep(STOP_GRACE)) => {
                    warn!("Aborting request {id} of a stopped server");
                    Err(Error::ConnectionClosed)
                }
            }
        };
        jsonrpc_response_in(Era::Modern, id, result)
    }

    /// Stop the endpoint, and wait until it has stopped: its subscriptions
    /// close, asks for client input fail, and the running requests get a
    /// grace period. Then the handler shuts down.
    pub async fn shutdown(&self) {
        self.stopped
            .get_or_init(|| async {
                let overdue = sleep(STOP_GRACE);
                self.shared.closed.cancel();
                self.shared.held.close();
                // Each request ends within the grace period.
                drop(self.active.write().await);
                tokio::select! {
                    biased;
                    () = self.shared.held.drain() => {}
                    () = overdue => warn!("Aborting the handlers of a stopped server"),
                }
                if let Some(handler) = self.handler.get()
                    && let Err(error) = caught(handler.on_shutdown()).await
                {
                    error!("Error during server shutdown: {error}");
                }
            })
            .await;
    }

    /// Return the result of one request.
    async fn answer(&self, request: ModernRequest) -> Result<serde_json::Map<String, Value>> {
        let ModernRequest {
            request,
            context,
            principal,
            param_headers,
            mut extensions,
            cancel,
            notifications,
        } = request;
        if let Some(principal) = principal {
            extensions.insert(principal);
        }
        let outlet = Outlet::Channel(notifications);
        let ctx = ServerCtx::new(Arc::clone(&self.shared), ClientPeer::absent(), outlet)
            .with_extensions(extensions)
            .for_request(request.id.clone(), cancel)
            .with_request_context(context);
        let handler = self
            .handler
            .get_or_try_init(|| async {
                let handler = self.server.create_handler();
                // The handler can keep the context, whose request then ends.
                let ctx = ctx.for_dispatch(None);
                let _closing = ctx.scope.close_on_drop();
                handler.on_connect(&ctx, REMOTE_ADDR).await?;
                Ok::<_, Error>(handler)
            })
            .await?;
        if request.request.method == "tools/call" {
            let params = request.request.params.as_ref();
            let param = |name| params.and_then(|params| params.other.get(name));
            if let Some(name) = param("name").and_then(Value::as_str) {
                self.check_param_headers(
                    handler.as_ref(),
                    &ctx,
                    name,
                    &param_headers,
                    param("arguments"),
                )
                .await?;
            }
        }
        dispatch(handler.as_ref(), Some(handler), &ctx, request.request).await
    }

    /// Check the headers of a call of the tool `name` against the annotations
    /// of the tool: each annotated argument needs a header that matches it,
    /// and each header of an annotation needs its argument.
    async fn check_param_headers(
        &self,
        handler: &dyn ServerHandler,
        ctx: &ServerCtx,
        name: &str,
        headers: &ParamHeaders,
        arguments: Option<&Value>,
    ) -> Result<()> {
        // The handler can change its tools without a notification, so only
        // its current list can refuse a call.
        let cached = self
            .shared
            .header_params
            .lock()
            .expect("the header parameter cache is not poisoned")
            .get(name)
            .cloned();
        if let Some(params) = cached
            && check_headers(&params, headers, arguments).is_ok()
        {
            return Ok(());
        }
        match self.list_header_params(handler, ctx, name).await? {
            Some(params) => check_headers(&params, headers, arguments),
            None => Ok(()),
        }
    }

    /// Return the header parameters of the tool `name` from the handler's
    /// tool list, and cache them. A tool that the list lacks has none to
    /// check, and its call fails on its own. A tool with invalid annotations
    /// is the handler's error, and has none to check either.
    async fn list_header_params(
        &self,
        handler: &dyn ServerHandler,
        ctx: &ServerCtx,
        name: &str,
    ) -> Result<Option<Arc<[HeaderParam]>>> {
        let mut cursor = None;
        for _ in 0..MAX_TOOL_PAGES {
            let page = handler.list_tools(ctx, cursor).await?;
            if let Some(tool) = page.tools.iter().find(|tool| tool.name == name) {
                let params: Arc<[HeaderParam]> = match tool.header_params() {
                    Ok(params) => params.into(),
                    Err(error) => {
                        warn!("{error}");
                        Arc::from([])
                    }
                };
                self.shared
                    .header_params
                    .lock()
                    .expect("the header parameter cache is not poisoned")
                    .insert(name.to_owned(), Arc::clone(&params));
                return Ok(Some(params));
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(None)
    }
}

/// Check the parameter headers of a call against the header parameters of its
/// tool.
fn check_headers(
    params: &[HeaderParam],
    headers: &ParamHeaders,
    arguments: Option<&Value>,
) -> Result<()> {
    for param in params {
        let header = headers.0.get(&param.name.to_ascii_lowercase());
        if !param.matches(header.map(String::as_str), arguments) {
            let body = param
                .value_in(arguments)
                .map_err(|error| Error::HeaderMismatch(error.to_string()))?;
            return Err(Error::HeaderMismatch(format!(
                "{} header value {} does not match body value {}",
                param.header_name(),
                header.map_or("(none)".to_owned(), |value| format!("'{value}'")),
                body.map_or("(none)".to_owned(), |value| format!("'{value}'")),
            )));
        }
    }
    Ok(())
}
