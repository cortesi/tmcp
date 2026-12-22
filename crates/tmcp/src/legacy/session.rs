//! The state that a legacy connection keeps between its requests: the
//! `initialize` handshake, the log level, and the followed resources.

use std::{
    collections::BTreeSet,
    sync::{Mutex, OnceLock},
};

use crate::{
    Error, RequestContext, Result, ServerCtx, ServerHandler,
    connection::describe,
    era::unsupported_version,
    schema::{
        ClientCapabilities, Era, Implementation, LoggingLevel, ProtocolVersion, ServerCapabilities,
        ServerNotification, SupportedProtocolVersions, legacy::InitializeResult,
    },
    server::{
        dispatch::Shared,
        subscriptions::{ChangeQueue, follows},
    },
};

/// The legacy state of a server connection.
#[derive(Default)]
pub struct LegacyState {
    /// The session, from its handshake on.
    pub session: OnceLock<LegacySession>,
    /// The resource URIs that the client subscribed to.
    followed: Mutex<BTreeSet<String>>,
    /// The changes that found no room in the queue of the writer, which sends
    /// them later.
    pub deferred: ChangeQueue,
}

impl LegacyState {
    /// Return the resource URIs that the client subscribed to.
    pub fn followed(&self) -> Vec<String> {
        let followed = self.followed.lock().expect("legacy resources lock");
        followed.iter().cloned().collect()
    }

    /// Keep a change that found no room in the queue of the writer.
    pub fn defer(&self, notification: ServerNotification) {
        self.deferred.push(notification, |uri| {
            let followed = self.followed.lock().expect("legacy resources lock");
            followed.iter().find(|above| follows(above, uri)).cloned()
        });
    }

    /// Return whether the client receives `notification`, which concerns the
    /// server or the connection.
    ///
    /// The capabilities that the server advertised gate each kind, and an
    /// update of a resource needs a subscription.
    pub fn admits(&self, notification: &ServerNotification) -> bool {
        let Some(session) = self.session.get() else {
            return false;
        };
        let caps = &session.server_capabilities;
        let resources = caps.resources.as_ref();
        match notification {
            ServerNotification::LoggingMessage { level, .. } => session.admits_log(*level),
            ServerNotification::ResourceUpdated { uri, .. } => {
                resources.and_then(|caps| caps.subscribe) == Some(true)
                    && self
                        .followed
                        .lock()
                        .expect("legacy resources lock")
                        .iter()
                        .any(|followed| follows(followed, uri))
            }
            ServerNotification::ResourceListChanged { .. } => {
                resources.and_then(|caps| caps.list_changed) == Some(true)
            }
            ServerNotification::ToolListChanged { .. } => {
                caps.tools.as_ref().and_then(|caps| caps.list_changed) == Some(true)
            }
            ServerNotification::PromptListChanged { .. } => {
                caps.prompts.as_ref().and_then(|caps| caps.list_changed) == Some(true)
            }
            ServerNotification::ElicitationComplete { .. }
            | ServerNotification::Progress { .. }
            | ServerNotification::Cancelled { .. } => true,
            // Subscriptions and the Tasks extension are modern only.
            ServerNotification::TaskStatus { .. }
            | ServerNotification::SubscriptionsAcknowledged { .. } => false,
        }
    }
}

/// A legacy session, from its `initialize` handshake.
#[derive(Debug)]
pub struct LegacySession {
    /// The negotiated protocol version.
    protocol_version: ProtocolVersion,
    /// The capabilities that the client declared.
    client_capabilities: ClientCapabilities,
    /// The client software.
    client_info: Implementation,
    /// The capabilities that the server advertised.
    server_capabilities: ServerCapabilities,
    /// The level that the client set with `logging/setLevel`.
    log_level: Mutex<Option<LoggingLevel>>,
}

impl LegacySession {
    /// Start the session of an `initialize` request.
    ///
    /// The session has the requested version when the server supports it, and
    /// else the newest legacy version of the server.
    ///
    /// # Errors
    ///
    /// Returns an unsupported-version error when the server has no legacy
    /// version.
    pub fn negotiate(
        versions: &SupportedProtocolVersions,
        requested: &ProtocolVersion,
        client_capabilities: ClientCapabilities,
        client_info: Implementation,
    ) -> Result<Self> {
        let Some(legacy) = versions.of_era(Era::Legacy) else {
            return Err(unsupported_version(versions, requested.as_str()));
        };
        let protocol_version = if legacy.contains(requested) {
            requested
        } else {
            legacy.preferred()
        };
        Ok(Self {
            protocol_version: protocol_version.clone(),
            client_capabilities,
            client_info,
            server_capabilities: ServerCapabilities::default(),
            log_level: Mutex::default(),
        })
    }

    /// Record what `handler` says about the server in the context `ctx` of
    /// the session, and return the result of the `initialize` request.
    ///
    /// # Errors
    ///
    /// Returns the error of [`ServerHandler::describe`].
    pub async fn describe<H: ServerHandler + ?Sized>(
        &mut self,
        handler: &H,
        ctx: &ServerCtx,
    ) -> Result<InitializeResult> {
        let description = describe(handler, ctx).await?;
        self.server_capabilities = description.capabilities.clone();
        Ok(InitializeResult::new(
            description,
            self.protocol_version.clone(),
        ))
    }

    /// Return the request context of a request in this session.
    pub fn request_context(&self) -> RequestContext {
        RequestContext {
            protocol_version: self.protocol_version.clone(),
            client_capabilities: self.client_capabilities.clone(),
            client_info: Some(self.client_info.clone()),
            log_level: *self.log_level.lock().expect("legacy log level lock"),
        }
    }

    /// Record the level of a `logging/setLevel` request.
    pub fn set_log_level(&self, level: LoggingLevel) {
        *self.log_level.lock().expect("legacy log level lock") = Some(level);
    }

    /// Return whether the client receives a log message of `level`. Without a
    /// level of its own, it receives every message.
    fn admits_log(&self, level: LoggingLevel) -> bool {
        self.server_capabilities.logging.is_some()
            && self
                .log_level
                .lock()
                .expect("legacy log level lock")
                .is_none_or(|minimum| level >= minimum)
    }
}

/// Add `uri` to the followed resources of the client, or remove it, and tell
/// the handler.
///
/// # Errors
///
/// Returns [`Error::MethodNotFound`] when the server offers no resource
/// subscriptions. The error of the handler undoes the change.
pub async fn follow<H: ServerHandler + ?Sized>(
    handler: &H,
    ctx: &ServerCtx,
    shared: &Shared,
    uri: String,
    followed: bool,
) -> Result<()> {
    let capabilities = describe(handler, ctx).await?.capabilities;
    if capabilities.resources.and_then(|caps| caps.subscribe) != Some(true) {
        return Err(Error::MethodNotFound(
            if followed {
                "resources/subscribe"
            } else {
                "resources/unsubscribe"
            }
            .to_owned(),
        ));
    }
    let set = |followed| {
        let mut uris = shared
            .legacy
            .followed
            .lock()
            .expect("legacy resources lock");
        if followed {
            uris.insert(uri.clone())
        } else {
            uris.remove(&uri)
        }
    };
    let mut reported = shared.reported.lock().await;
    let changed = set(followed);
    let outcome = shared.report_resources(&mut reported, handler, ctx).await;
    if outcome.is_err() && changed {
        set(!followed);
    }
    outcome
}

/// Drop the followed resources of a connection that ends, and tell the
/// handler.
pub async fn unfollow_all<H: ServerHandler + ?Sized>(
    handler: &H,
    ctx: &ServerCtx,
    shared: &Shared,
) -> Result<()> {
    let mut reported = shared.reported.lock().await;
    shared
        .legacy
        .followed
        .lock()
        .expect("legacy resources lock")
        .clear();
    shared.report_resources(&mut reported, handler, ctx).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Return the state of a legacy connection to a server with
    /// `capabilities`.
    fn state(capabilities: ServerCapabilities) -> LegacyState {
        let state = LegacyState::default();
        state
            .session
            .set(LegacySession {
                protocol_version: ProtocolVersion::V2025_11_25,
                client_capabilities: ClientCapabilities::default(),
                client_info: Implementation::new("c", "1"),
                server_capabilities: capabilities,
                log_level: Mutex::default(),
            })
            .unwrap();
        state
    }

    #[test]
    fn the_log_level_and_the_capability_gate_log_messages() {
        let log = |level| ServerNotification::logging_message(level, None, json!("x"));
        let silent = state(ServerCapabilities::default());
        assert!(!silent.admits(&log(LoggingLevel::Error)));

        let state = state(ServerCapabilities::default().with_logging());
        assert!(state.admits(&log(LoggingLevel::Debug)));
        state
            .session
            .get()
            .unwrap()
            .set_log_level(LoggingLevel::Warning);
        assert!(!state.admits(&log(LoggingLevel::Info)));
        assert!(state.admits(&log(LoggingLevel::Error)));
    }

    #[test]
    fn a_resource_update_needs_a_subscription() {
        let state = state(ServerCapabilities::default().with_resources_subscribe());
        let update = ServerNotification::resource_updated("file:///dir/a");
        assert!(!state.admits(&update));
        state
            .followed
            .lock()
            .unwrap()
            .insert("file:///dir".to_owned());
        assert!(state.admits(&update));
    }

    #[test]
    fn no_notification_goes_out_before_the_handshake() {
        assert!(!LegacyState::default().admits(&ServerNotification::elicitation_complete("e")));
    }
}
