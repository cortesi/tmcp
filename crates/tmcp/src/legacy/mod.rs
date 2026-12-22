//! Operations that exist only in the legacy era of MCP (2025-11-25 and
//! earlier).
//!
//! A modern request has no way to reach these: the modern era lets no server
//! send requests to its client. Everything here goes away when tmcp drops the
//! legacy era, so code that uses it is easy to find and remove. Rehearse that
//! removal with `SupportedProtocolVersions::modern_only()`.

/// The legacy half of the client.
pub(crate) mod client;
/// The state of a legacy connection.
pub(crate) mod session;
/// The stream of one legacy request.
pub(crate) mod stream;

use serde::de::DeserializeOwned;

use crate::{Result, context::ServerCtx, custom::CustomRequest, schema::ServerNotification};

/// The legacy-only operations of a server context, from
/// [`ServerCtx::legacy`].
#[derive(Clone, Copy)]
pub struct LegacyCtx<'a> {
    /// The context of the legacy request or connection.
    ctx: &'a ServerCtx,
}

impl<'a> LegacyCtx<'a> {
    /// Wrap the context of a legacy request or connection.
    pub(crate) fn new(ctx: &'a ServerCtx) -> Self {
        Self { ctx }
    }

    /// Send a custom request to the client and wait for its result.
    ///
    /// The client answers with
    /// [`ClientHandler::custom_request`](crate::ClientHandler::custom_request),
    /// and the result decodes into `T`. A client without an answer for the
    /// method returns [`Error::MethodNotFound`](crate::Error::MethodNotFound).
    ///
    /// The deadline of the request starts before its send, so a slow
    /// transport counts toward it. The client sees the request cancelled when
    /// the server stops waiting: when the caller drops the future, for
    /// example in `tokio::select!`, also during the send, or when the
    /// deadline of the request passes
    /// ([`Error::Timeout`](crate::Error::Timeout)). The cancellation notice
    /// does not use the bounded notification queue, so a full queue does not
    /// drop it. When the connection ends, the request fails with
    /// [`Error::ConnectionClosed`](crate::Error::ConnectionClosed).
    ///
    /// The cancellation of the current request does not cancel the custom
    /// request. Select on [`ServerCtx::cancelled`] for that.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PayloadTooLarge`](crate::Error::PayloadTooLarge) when
    /// the params or the result are larger than the payload limit of the
    /// request. The server does not send params over the limit.
    pub async fn send_request<T>(&self, request: CustomRequest) -> Result<T>
    where
        T: DeserializeOwned,
    {
        self.ctx.send_custom_request(request).await
    }

    /// Send a notification to the client that belongs to no request of it.
    ///
    /// [`ServerCtx::notify`] drops the progress and the log messages of a
    /// request that has ended. This method sends them as long as the
    /// connection lives, also from a context that outlives its request, such
    /// as the one of
    /// [`ServerHandler::on_connect`](crate::ServerHandler::on_connect). A
    /// console or a background task of the server uses it.
    ///
    /// The capabilities of the server and the log level of the client gate
    /// the notification as usual, so nothing goes out before the `initialize`
    /// handshake is over. Send progress only for a token of a request that
    /// still runs, with rising values.
    ///
    /// # Errors
    ///
    /// Returns an error when the notification queue is full or closed. A
    /// notification that the client does not receive is not an error.
    pub fn notify(&self, notification: &ServerNotification) -> Result<()> {
        self.ctx.shared.notify_legacy(notification)
    }

    /// Send a ping request to the client and wait for the response.
    ///
    /// # Errors
    ///
    /// Returns the error of the request, such as a timeout or a closed
    /// connection.
    pub async fn ping(&self) -> Result<()> {
        self.ctx.ping_client().await
    }
}
