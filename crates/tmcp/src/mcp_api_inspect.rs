//! Inspection of MCP APIs from server handlers and connected clients.

use std::collections::HashSet;

use tokio::sync::mpsc;

use crate::{
    Client, ClientHandler, Error, McpApi, RequestContext, Result, ServerCtx, ServerHandler,
    connection::describe,
    schema::{
        ClientCapabilities, Cursor, Implementation, ServerCapabilities, ServerNotification,
        SupportedProtocolVersions,
    },
};

/// Notification buffer used by the synthetic inspection context.
///
/// Notifications emitted during inspection are buffered, never drained, so the
/// buffer bounds how often a handler can notify while being inspected.
const INSPECTION_NOTIFICATION_BUFFER: usize = 256;

/// Inspect a server handler, as a client without capabilities sees it.
///
/// # Errors
///
/// Returns any error raised by the handler's describe or listing methods.
pub async fn inspect_server(handler: &(impl ServerHandler + ?Sized)) -> Result<McpApi> {
    // The receiver must stay alive for the whole inspection so handlers that
    // notify during describe or listing do not fail on a closed channel.
    let (ctx, _notification_rx) = inspection_context();
    let ctx = &ctx;
    let server = describe(handler, ctx).await?;
    let ServerCapabilities {
        tools,
        resources,
        prompts,
        ..
    } = &server.capabilities;
    Ok(McpApi {
        tools: collect_pages(tools.is_some(), "tools/list", |cursor| async move {
            let page = handler.list_tools(ctx, cursor).await?;
            Ok((page.tools, page.next_cursor))
        })
        .await?,
        resources: collect_pages(resources.is_some(), "resources/list", |cursor| async move {
            let page = handler.list_resources(ctx, cursor).await?;
            Ok((page.resources, page.next_cursor))
        })
        .await?,
        resource_templates: collect_pages(
            resources.is_some(),
            "resources/templates/list",
            |cursor| async move {
                let page = handler.list_resource_templates(ctx, cursor).await?;
                Ok((page.resource_templates, page.next_cursor))
            },
        )
        .await?,
        prompts: collect_pages(prompts.is_some(), "prompts/list", |cursor| async move {
            let page = handler.list_prompts(ctx, cursor).await?;
            Ok((page.prompts, page.next_cursor))
        })
        .await?,
        server,
    })
}

/// Inspect the server of an initialized client.
///
/// # Errors
///
/// Returns [`Error::InvalidRequest`] before [`Client::init`], and any error of
/// the server's listing methods.
pub async fn inspect_client<C: ClientHandler + 'static>(client: &Client<C>) -> Result<McpApi> {
    let server = client.server().cloned().ok_or_else(|| {
        Error::InvalidRequest("inspect_client needs an initialized client".to_owned())
    })?;
    let ServerCapabilities {
        tools,
        resources,
        prompts,
        ..
    } = &server.capabilities;
    Ok(McpApi {
        tools: collect_pages(tools.is_some(), "tools/list", |cursor| async move {
            let page = client.list_tools(cursor).await?;
            Ok((page.tools, page.next_cursor))
        })
        .await?,
        resources: collect_pages(resources.is_some(), "resources/list", |cursor| async move {
            let page = client.list_resources(cursor).await?;
            Ok((page.resources, page.next_cursor))
        })
        .await?,
        resource_templates: collect_pages(
            resources.is_some(),
            "resources/templates/list",
            |cursor| async move {
                let page = client.list_resource_templates(cursor).await?;
                Ok((page.resource_templates, page.next_cursor))
            },
        )
        .await?,
        prompts: collect_pages(prompts.is_some(), "prompts/list", |cursor| async move {
            let page = client.list_prompts(cursor).await?;
            Ok((page.prompts, page.next_cursor))
        })
        .await?,
        server,
    })
}

/// Build a request context suitable for direct handler inspection.
///
/// Returns the context together with its notification receiver; the caller
/// must keep the receiver alive so `ServerCtx::notify` succeeds during
/// inspection.
fn inspection_context() -> (ServerCtx, mpsc::Receiver<ServerNotification>) {
    let (notification_tx, notification_rx) = mpsc::channel(INSPECTION_NOTIFICATION_BUFFER);
    let ctx = ServerCtx::notification_only(notification_tx).with_request_context(RequestContext {
        protocol_version: SupportedProtocolVersions::default().preferred().clone(),
        client_capabilities: ClientCapabilities::default(),
        client_info: Some(Implementation::new(
            "tmcp-inspector",
            env!("CARGO_PKG_VERSION"),
        )),
        log_level: None,
    });
    (ctx, notification_rx)
}

/// Collect every page that `fetch` returns for the method `operation`, or
/// nothing when the server does not advertise it.
async fn collect_pages<T, F>(
    advertised: bool,
    operation: &str,
    fetch: impl Fn(Option<Cursor>) -> F,
) -> Result<Vec<T>>
where
    F: Future<Output = Result<(Vec<T>, Option<Cursor>)>>,
{
    let mut items = Vec::new();
    if !advertised {
        return Ok(items);
    }
    let mut seen = HashSet::new();
    let mut cursor = None;
    loop {
        let (page, next) = fetch(cursor).await?;
        items.extend(page);
        let Some(next) = next else {
            return Ok(items);
        };
        // A cycle of cursors would never end.
        if !seen.insert(next.clone()) {
            return Err(Error::Protocol(format!(
                "{operation} returned repeated pagination cursor `{next}`"
            )));
        }
        cursor = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::schema::ServerDescription;

    /// A server without anything.
    struct Bare;

    #[async_trait]
    impl ServerHandler for Bare {
        async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
            Ok(ServerDescription::new("bare"))
        }
    }

    #[test]
    fn an_inspection_can_run_on_a_spawned_task() {
        fn assert_send(_future: impl Future + Send) {}
        assert_send(inspect_client(&Client::new("client", "1")));
        assert_send(inspect_server(&Bare));
    }
}
