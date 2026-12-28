//! The legacy half of the client: the `initialize` handshake, the requests
//! that only a legacy server knows, the requests that a legacy server sends,
//! and subscriptions that the client emulates.

use std::{collections::HashSet, future::Future, mem, sync::Arc};

use serde_json::Value;
use tokio::{runtime::Handle, sync::Mutex};
use tracing::{debug, error};

use crate::{
    Error, Result,
    client::{Subscription, SubscriptionRegistry},
    connection::ClientHandler,
    context::ClientCtx,
    custom::{check_payload, is_server_request_method},
    jsonrpc::{create_jsonrpc_notification, jsonrpc_response, params_object, parse_typed_request},
    request_handler::RequestHandler,
    schema::{
        ClientCapabilities, ClientNotification, ClientRequest, EmptyResult, Implementation,
        JSONRPCMessage, JSONRPCRequest, JSONRPCResponse, LoggingLevel, Request, RequestParams,
        ServerCapabilities, ServerRequest, SubscriptionFilter, SupportedProtocolVersions,
        legacy::InitializeResult,
    },
    server::subscriptions::accept,
};

/// The operations of a client on a legacy connection.
pub struct LegacyClient<'a> {
    /// The requests of the client.
    pub requests: &'a RequestHandler,
}

impl LegacyClient<'_> {
    /// Run the `initialize` handshake. The client offers the preferred one of
    /// `versions`, its legacy versions.
    pub async fn handshake(
        &self,
        versions: &SupportedProtocolVersions,
        capabilities: ClientCapabilities,
        client_info: Implementation,
    ) -> Result<InitializeResult> {
        let request =
            ClientRequest::initialize(versions.preferred().clone(), capabilities, client_info);
        let result: InitializeResult = self.requests.request(&request, None).await?;
        if !versions.contains(&result.protocol_version) {
            return Err(Error::Protocol(format!(
                "server selected unsupported protocol version `{}`",
                result.protocol_version
            )));
        }
        let initialized = create_jsonrpc_notification(&ClientNotification::initialized());
        self.requests
            .send_message(JSONRPCMessage::Notification(initialized))
            .await?;
        Ok(result)
    }

    /// Send `ping`.
    pub async fn ping(&self) -> Result<()> {
        self.request(ClientRequest::ping()).await
    }

    /// Send `logging/setLevel`.
    pub async fn set_level(&self, level: LoggingLevel) -> Result<()> {
        self.request(ClientRequest::set_level(level)).await
    }

    /// Emulate a subscription: follow `filter` among the notifications of the
    /// connection, and subscribe to its resources.
    pub async fn listen(
        &self,
        registry: &Arc<SubscriptionRegistry>,
        capabilities: &ServerCapabilities,
        filter: &SubscriptionFilter,
    ) -> Result<Subscription> {
        let accepted = accept(filter, capabilities);
        let follow = Follow {
            uris: accepted.resource_subscriptions.clone().unwrap_or_default(),
            requests: self.requests.clone(),
            registry: Arc::clone(registry),
        };
        let uris = follow.uris.clone();
        // Open the subscription first: an update can follow the response of
        // the server at once, and dropping it cleans up after a refusal.
        let registration =
            registry.register(self.requests.next_request_id(), Some(accepted.clone()));
        let subscription = Subscription::emulated(registration, accepted, follow);
        for uri in uris {
            // On its own task: another subscription can rely on a request that
            // the drop of this future would cancel.
            let (requests, registry) = (self.requests.clone(), Arc::clone(registry));
            let update = async move { registry.followed.update(&requests, &registry, &uri).await };
            tokio::spawn(update)
                .await
                .map_err(|error| Error::InternalError(format!("subscribe failed: {error}")))??;
        }
        Ok(subscription)
    }

    /// Send a request whose result says nothing.
    async fn request(&self, request: ClientRequest) -> Result<()> {
        let _: EmptyResult = self.requests.request(&request, None).await?;
        Ok(())
    }
}

/// The resources that the server believes the client to be subscribed to.
#[derive(Default)]
pub struct FollowedResources(Mutex<HashSet<String>>);

impl FollowedResources {
    /// Subscribe to `uri` when an open subscription follows it, and
    /// unsubscribe when none does.
    ///
    /// The updates run one at a time, so the requests for a resource reach the
    /// server in the order of the changes that they carry. Run each one to its
    /// end: a dropped one would cancel its request, whatever the server did.
    async fn update(
        &self,
        requests: &RequestHandler,
        registry: &SubscriptionRegistry,
        uri: &str,
    ) -> Result<()> {
        let mut followed = self.0.lock().await;
        if registry.is_closed() {
            // The request would go to the next connection of the client.
            return Err(Error::ConnectionClosed);
        }
        let client = LegacyClient { requests };
        match (registry.follows(uri), followed.contains(uri)) {
            (true, false) => {
                client.request(ClientRequest::subscribe(uri)).await?;
                followed.insert(uri.to_owned());
                Ok(())
            }
            (false, true) => {
                followed.remove(uri);
                client.request(ClientRequest::unsubscribe(uri)).await
            }
            _ => Ok(()),
        }
    }
}

/// The resources that one emulated subscription follows. Dropping it
/// unsubscribes from those that no other subscription follows.
pub struct Follow {
    /// The URIs of the resources.
    uris: Vec<String>,
    /// The requests of the client.
    requests: RequestHandler,
    /// The subscriptions of the connection.
    registry: Arc<SubscriptionRegistry>,
}

impl Drop for Follow {
    fn drop(&mut self) {
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        if self.uris.is_empty() || self.registry.is_closed() {
            return;
        }
        let uris = mem::take(&mut self.uris);
        let requests = self.requests.clone();
        let registry = Arc::clone(&self.registry);
        runtime.spawn(async move {
            for uri in uris {
                if let Err(error) = registry.followed.update(&requests, &registry, &uri).await {
                    debug!("Failed to stop following {uri}: {error}");
                }
            }
        });
    }
}

/// Answer a request of the server on its own task, so that the connection
/// goes on.
///
/// `context` is the context of the request. A request that the server
/// cancelled, or whose connection closed, gets no response.
pub fn serve_request<C: ClientHandler + 'static>(
    handler: Arc<C>,
    context: ClientCtx,
    request: JSONRPCRequest,
    requests: RequestHandler,
) {
    debug!("Client received request from server: {:?}", request.id);
    tokio::spawn(async move {
        let response = handle_server_request(handler.as_ref(), &context, request).await;
        if context.finish_request() {
            debug!(
                "Client suppressing response for cancelled request: {:?}",
                context.request_id()
            );
            return;
        }
        send_response(requests, context.cancelled(), response).await;
    });
}

/// Send a response to the server, until `cancelled` resolves: the server can
/// leave while the response waits for the transport.
///
/// An error response replaces a response that the transport refuses, because
/// it is too large.
pub async fn send_response(
    requests: RequestHandler,
    cancelled: impl Future<Output = ()>,
    response: JSONRPCResponse,
) {
    let send = async {
        let id = RequestHandler::response_id(&response);
        let sent = requests.send_message(JSONRPCMessage::Response(response));
        match (sent.await, id) {
            (Err(error @ Error::InvalidMessageFormat { .. }), Some(id)) => {
                error!("A response was not sent: {error}");
                let refusal = jsonrpc_response::<()>(id, Err(error));
                requests
                    .send_message(JSONRPCMessage::Response(refusal))
                    .await
            }
            (sent, _) => sent,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => {}
        sent = send => {
            if let Err(e) = sent {
                error!("Failed to send response to server: {}", e);
            }
        }
    }
}

/// Handle a request from the server using the ClientHandler trait.
///
/// `context` is the context of this request. A standard request goes to
/// [`ClientHandler::handle_request`], and each other method to
/// [`ClientHandler::custom_request`].
pub async fn handle_server_request<C: ClientHandler + ?Sized>(
    handler: &C,
    context: &ClientCtx,
    request: JSONRPCRequest,
) -> JSONRPCResponse {
    let JSONRPCRequest {
        id,
        request: Request { method, params },
        ..
    } = request;

    let result = if is_server_request_method(&method) {
        match parse_typed_request::<ServerRequest>(&method, params) {
            Ok(server_request) => handler.handle_request(context, server_request).await,
            Err(e) => Err(e),
        }
    } else {
        handle_custom_request(handler, context, &method, params).await
    };
    jsonrpc_response(id, result)
}

/// Check the params of a custom request against the limit of the handler, and
/// pass the request to it.
async fn handle_custom_request<C: ClientHandler + ?Sized>(
    handler: &C,
    context: &ClientCtx,
    method: &str,
    params: Option<RequestParams>,
) -> Result<Value> {
    let params = params.map(params_object).transpose()?;
    if let Some(params) = &params {
        check_payload(method, params, handler.custom_request_limit())?;
    }
    handler
        .custom_request(context, method, params.map(Value::Object))
        .await
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use futures::{FutureExt, StreamExt};
    use serde_json::json;

    use super::*;
    use crate::{schema::RequestId, transport::TestTransport};

    /// The frame limit of the transport of the tests.
    const LIMIT: usize = 4096;

    #[tokio::test]
    async fn an_error_replaces_a_response_over_the_frame_limit() {
        let (client, server) = TestTransport::create_pair_with_limit(LIMIT);
        let (sink, _incoming) = client.framed().expect("a stream").split();
        let requests = RequestHandler::new(Some(Arc::new(Mutex::new(sink))), "req".to_owned());
        let mut server = server.framed().expect("a stream");
        let large = "x".repeat(LIMIT);
        for response in [
            jsonrpc_response(RequestId::Number(1), Ok(json!({"data": large}))),
            jsonrpc_response::<()>(
                RequestId::Number(2),
                Err(Error::InternalError(large.clone())),
            ),
            // No response with this ID fits.
            jsonrpc_response(RequestId::String(large), Ok(json!({}))),
            jsonrpc_response(RequestId::Number(3), Ok(json!({"data": "small"}))),
        ] {
            send_response(requests.clone(), pending(), response).await;
        }
        let mut next = || {
            let incoming = server.next().now_or_never().flatten().expect("a response");
            serde_json::to_value(incoming.expect("a message").message).expect("JSON")
        };
        for id in [1, 2] {
            let refused = next();
            assert_eq!(refused["id"], id, "{refused}");
            assert_eq!(refused["error"]["code"], -32603, "{refused}");
        }
        let small = next();
        assert_eq!(small["id"], 3, "{small}");
        assert_eq!(small["result"]["data"], "small", "{small}");
    }
}
