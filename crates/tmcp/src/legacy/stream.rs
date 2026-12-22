//! The messages of a server that belong to one legacy request.

use std::sync::Arc;

use crate::{
    jsonrpc::notification_message,
    schema::{JSONRPCMessage, RequestId, ServerNotification},
};

/// Takes the messages that a legacy request sends before its response: its
/// progress, its log messages, and the requests of its handler to the client.
///
/// A transport with one stream for each request puts it into the extensions
/// of the request. Without it, these messages share the stream of the
/// connection. The response always goes to the connection, after the messages
/// that came before it. A context can outlive its request, so messages can
/// also arrive after the response.
#[derive(Clone)]
pub struct RequestStream(Arc<dyn Fn(JSONRPCMessage) + Send + Sync>);

impl RequestStream {
    /// Create a stream that gives each message to `deliver`, which must not
    /// block.
    pub fn new(deliver: impl Fn(JSONRPCMessage) + Send + Sync + 'static) -> Self {
        Self(Arc::new(deliver))
    }

    /// Send one message.
    pub(crate) fn send(&self, message: JSONRPCMessage) {
        (self.0)(message);
    }
}

/// Return the message that withdraws the request `id` of the server.
pub fn withdrawal(id: RequestId) -> JSONRPCMessage {
    notification_message(&ServerNotification::cancelled(
        Some(id),
        Some("the server stopped waiting for the response".to_owned()),
    ))
}
