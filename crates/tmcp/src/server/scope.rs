//! What one request may still send: its notification stream, its cancellation,
//! and its progress.

use std::{
    future::pending,
    sync::{Arc, Mutex},
};

use tokio::sync::mpsc::{self, error::TrySendError};
use tokio_util::sync::CancellationToken;

use crate::{
    Error, RequestContext, Result,
    jsonrpc::notification_message,
    legacy::stream::RequestStream,
    schema::{JSONRPCMessage, ProgressToken, ServerNotification},
};

/// Where notifications leave, in order.
#[derive(Clone)]
pub enum Outlet {
    /// The channel of a host, or of the response stream of one HTTP request.
    Channel(mpsc::Sender<ServerNotification>),
    /// The queue of the writer of a connection.
    Connection(mpsc::Sender<JSONRPCMessage>),
    /// The stream of one legacy request.
    Request(RequestStream),
}

impl Outlet {
    /// Queue `notification`, or fail at once when the queue is full.
    pub fn try_send(&self, notification: ServerNotification) -> Result<()> {
        match self {
            Self::Channel(channel) => channel.try_send(notification).map_err(|e| send_error(&e)),
            Self::Connection(queue) => queue
                .try_send(notification_message(&notification))
                .map_err(|e| send_error(&e)),
            Self::Request(stream) => {
                stream.send(notification_message(&notification));
                Ok(())
            }
        }
    }

    /// Queue `notification`, and wait while the queue is full.
    pub async fn send(&self, notification: ServerNotification) -> Result<()> {
        let sent = match self {
            Self::Channel(channel) => channel.send(notification).await.is_ok(),
            Self::Connection(queue) => queue
                .send(notification_message(&notification))
                .await
                .is_ok(),
            Self::Request(_) => return self.try_send(notification),
        };
        if sent {
            Ok(())
        } else {
            Err(Error::ConnectionClosed)
        }
    }
}

/// Convert the error of a bounded notification queue.
pub fn send_error<T>(error: &TrySendError<T>) -> Error {
    match error {
        TrySendError::Full(_) => Error::Transport("Notification queue full".into()),
        TrySendError::Closed(_) => Error::ConnectionClosed,
    }
}

/// The progress of one request.
struct Progress {
    /// The token that the client gave for it.
    token: ProgressToken,
    /// The value of the last notification.
    value: Mutex<Option<f64>>,
}

impl Progress {
    /// Record `value` for `token`, or refuse a token of another request and a
    /// value that does not rise.
    fn advance(&self, token: &ProgressToken, value: f64) -> Result<()> {
        if *token != self.token {
            return Err(Error::InvalidRequest(
                "progress needs the token of the current request".to_owned(),
            ));
        }
        let mut last = self.value.lock().expect("progress lock");
        if let Some(last) = *last
            && value <= last
        {
            return Err(Error::InvalidRequest(format!(
                "progress must rise with each notification, but {value} came after {last}"
            )));
        }
        *last = Some(value);
        Ok(())
    }
}

/// The request that a handler answers now.
///
/// A held handler moves from one request to the next, and its messages follow.
/// The scope of a connection has no request, and never closes.
#[derive(Clone)]
pub struct Scope {
    /// The protocol context of the request.
    pub request: Option<Arc<RequestContext>>,
    /// The cancellation of the request.
    cancel: Option<CancellationToken>,
    /// The progress of the request, when the client asked for it.
    progress: Option<Arc<Progress>>,
    /// Whether the request is unanswered. Its lock orders the messages of the
    /// request: none goes out after the request closes.
    open: Arc<Mutex<bool>>,
    /// Where the messages of the request go.
    pub outlet: Outlet,
}

impl Scope {
    /// Create the scope of a connection, whose messages go to `outlet`.
    pub fn new(outlet: Outlet) -> Self {
        Self {
            request: None,
            cancel: None,
            progress: None,
            open: Arc::new(Mutex::new(true)),
            outlet,
        }
    }

    /// Return the scope of a new request that `cancel` cancels.
    pub fn for_request(&self, cancel: CancellationToken) -> Self {
        Self {
            cancel: Some(cancel),
            ..Self::new(self.outlet.clone())
        }
    }

    /// Return this scope for one dispatch, which closes it on its own.
    pub fn reopened(&self) -> Self {
        Self {
            open: Arc::new(Mutex::new(true)),
            ..self.clone()
        }
    }

    /// Report progress for `token`, from the start.
    pub fn set_progress_token(&mut self, token: ProgressToken) {
        self.progress = Some(Arc::new(Progress {
            token,
            value: Mutex::default(),
        }));
    }

    /// Return the progress token of the request.
    pub fn progress_token(&self) -> Option<&ProgressToken> {
        self.progress.as_ref().map(|progress| &progress.token)
    }

    /// Go on with the progress of `earlier`, a request with the same token.
    pub fn continue_progress(&mut self, earlier: &Self) {
        if self.progress_token().is_some() && self.progress_token() == earlier.progress_token() {
            self.progress.clone_from(&earlier.progress);
        }
    }

    /// Return whether the request was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    /// Wait until the request is cancelled.
    pub async fn cancelled(&self) {
        match &self.cancel {
            Some(cancel) => cancel.cancelled().await,
            None => pending().await,
        }
    }

    /// Return a guard that ends the messages of the request when it drops,
    /// which is before the request is answered.
    pub fn close_on_drop(&self) -> CloseOnDrop {
        CloseOnDrop(Arc::clone(&self.open))
    }

    /// Return whether the request can still send messages, under its lock.
    fn is_live(&self, open: bool) -> bool {
        open && !self.is_cancelled()
    }

    /// Send a progress or log message of the request. A request that was
    /// answered or cancelled drops it, and one whose client did not ask for
    /// progress drops that.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidRequest`] for progress with the token of
    /// another request, or with a value that does not rise.
    pub fn send(&self, notification: ServerNotification) -> Result<()> {
        let open = self.open.lock().expect("request scope lock");
        if !self.is_live(*open) {
            return Ok(());
        }
        if let ServerNotification::Progress {
            progress_token,
            progress: value,
            ..
        } = &notification
        {
            let Some(progress) = &self.progress else {
                return Ok(());
            };
            progress.advance(progress_token, *value)?;
        }
        self.outlet.try_send(notification)
    }

    /// Report progress, unless the client did not ask for it.
    ///
    /// The lock covers the count and the send, so the values rise on the wire
    /// also when clones of a context report at the same time.
    pub fn send_progress(&self, total: Option<f64>, message: Option<&str>) -> Result<()> {
        let Some(progress) = &self.progress else {
            return Ok(());
        };
        let open = self.open.lock().expect("request scope lock");
        if !self.is_live(*open) {
            return Ok(());
        }
        let value = {
            let mut last = progress.value.lock().expect("progress lock");
            let next = last.unwrap_or_default() + 1.0;
            *last.insert(next)
        };
        self.outlet.try_send(ServerNotification::progress(
            progress.token.clone(),
            value,
            total,
            message.map(str::to_owned),
        ))
    }
}

/// Ends the messages of a request when it drops.
pub struct CloseOnDrop(Arc<Mutex<bool>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        *self.0.lock().expect("request scope lock") = false;
    }
}
