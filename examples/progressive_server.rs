//! Progressive discovery server example.
//!
//! Clients reveal the tools of a group with its `activate` tool. This suits
//! the protocol versions with a session, where each connection has its own
//! handler, so the server supports only those. In later versions a call must
//! not change the tool list: the operator of the server activates groups with
//! `ToolSet::activate_group`.
//!
//! Run with:
//!   cargo run --example progressive_server

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tmcp::{
    Group, Result, Server, ServerCtx, ToolResult, ToolSet, group, mcp_server,
    schema::{CallToolResult, SupportedProtocolVersions},
    tool_params, tool_result,
};

/// Parameters for the group echo tool.
#[derive(Debug)]
#[tool_params]
struct EchoParams {
    /// Message to echo back.
    message: String,
}

/// Echo tool response.
#[derive(Debug)]
#[tool_result]
struct EchoResponse {
    /// Echoed message.
    message: String,
}

/// Response listing current groups.
#[derive(Debug)]
#[tool_result]
struct GroupList {
    /// Currently registered group names.
    groups: Vec<String>,
}

/// File operation tool group.
#[derive(Debug, Group)]
#[group(description = "File operations")]
struct FileOps;

#[group]
impl FileOps {
    #[tool]
    /// Echo back a message within the file ops group.
    async fn echo(&self, params: EchoParams) -> ToolResult<EchoResponse> {
        Ok(EchoResponse {
            message: params.message,
        })
    }
}

/// Diagnostics tool group.
#[derive(Debug, Group)]
#[group(description = "Diagnostics")]
struct Diagnostics;

#[group]
impl Diagnostics {
    #[tool]
    /// Return a basic ping response.
    async fn ping(&self) -> ToolResult<EchoResponse> {
        Ok(EchoResponse {
            message: "pong".to_string(),
        })
    }
}

/// Workspace tools, with activation tools that report what they did.
#[derive(Group)]
struct Workspace {
    /// Tool registry that holds the state of the group.
    tools: ToolSet,
    /// Whether the workspace is ready for use.
    ready: Arc<AtomicBool>,
}

#[group]
impl Workspace {
    #[tool]
    /// Prepare the workspace and reveal its tools.
    async fn activate(&self, ctx: &ServerCtx) -> Result<CallToolResult> {
        self.switch(ctx, true).await
    }

    #[tool]
    /// Close the workspace and hide its tools.
    async fn deactivate(&self, ctx: &ServerCtx) -> Result<CallToolResult> {
        self.switch(ctx, false).await
    }

    #[tool]
    /// Report whether the workspace is ready.
    async fn status(&self) -> Result<CallToolResult> {
        let ready = self.ready.load(Ordering::Relaxed);
        Ok(CallToolResult::new().with_text_content(format!("workspace ready: {ready}")))
    }

    /// Open or close the workspace, and announce a change of the tool list.
    async fn switch(&self, ctx: &ServerCtx, open: bool) -> Result<CallToolResult> {
        self.ready.store(open, Ordering::Relaxed);
        let changed = if open {
            self.tools.activate_group("workspace").await?
        } else {
            self.tools.deactivate_group("workspace").await?
        };
        if changed {
            self.tools.notify_list_changed(ctx)?;
        }
        Ok(CallToolResult::new().with_text_content(format!("workspace open: {open}")))
    }
}

/// Server exposing progressive discovery groups.
#[derive(Default)]
struct ProgressiveServer {
    /// Tool registry for progressive discovery.
    tools: ToolSet,
    /// Whether the workspace is ready for use.
    workspace_ready: Arc<AtomicBool>,
}

#[mcp_server(toolset = "tools")]
impl ProgressiveServer {
    #[group]
    /// Root group for file operations.
    fn file_ops(&self) -> FileOps {
        FileOps
    }

    #[group]
    /// Root group for diagnostics.
    fn diagnostics(&self) -> Diagnostics {
        Diagnostics
    }

    #[group]
    /// Root group for workspace tools.
    fn workspace(&self) -> Workspace {
        Workspace {
            tools: self.tools.clone(),
            ready: self.workspace_ready.clone(),
        }
    }

    #[tool(always)]
    /// List registered group names.
    async fn list_groups(&self) -> ToolResult<GroupList> {
        let groups = self
            .tools
            .list_groups()
            .into_iter()
            .map(|group| group.name)
            .collect();
        Ok(GroupList { groups })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    Server::new(ProgressiveServer::default)
        .with_protocol_versions(SupportedProtocolVersions::legacy_only())
        .serve_stdio()
        .await
}
