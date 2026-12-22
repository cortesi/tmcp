//! Runtime support of the code that tmcp's macros generate.
//!
//! This module is an implementation detail of the tmcp macros and carries no
//! stability guarantees; do not use it directly.

pub use async_trait;
pub use schemars;
use schemars::JsonSchema;
pub use serde;
use serde::Serialize;
pub use serde_json;

pub use crate::toolset::{GroupDispatch, register_group, tool_in_group};
use crate::{
    Error, Result, TOOL_ERROR_INTERNAL, ToolError, ToolResult, ToolSet, Visibility,
    schema::{CallToolResponse, CallToolResult, Cursor, ListToolsResult, Tool},
    toolset::{check_tool, refuse_cursor},
};

/// What a `#[tool]` function returns.
#[diagnostic::on_unimplemented(
    message = "a tool cannot return `{Self}`",
    label = "not a tool result",
    note = "a tool returns `tmcp::Result<CallToolResult>`, or `ToolResult<T>` where `T` derives `ToolResponse`"
)]
pub trait ToolOutcome {
    /// Return the response of the call, or the error that answers it.
    fn into_response(self) -> Result<CallToolResponse>;
}

impl<T: Into<CallToolResponse>> ToolOutcome for Result<T> {
    fn into_response(self) -> Result<CallToolResponse> {
        self.map(Into::into)
    }
}

impl<T: Into<CallToolResult>> ToolOutcome for ToolResult<T> {
    fn into_response(self) -> Result<CallToolResponse> {
        match self {
            Ok(value) => Ok(CallToolResponse::Result(value.into())),
            Err(error) => tool_error(error),
        }
    }
}

/// Return the response of a call that fails with `error`.
pub fn tool_error(error: ToolError) -> Result<CallToolResponse> {
    CallToolResult::try_from(error).map(Into::into)
}

/// Encode the output of a tool as structured content.
pub fn structured_result(output: impl Serialize) -> CallToolResult {
    CallToolResult::structured(output)
        .unwrap_or_else(|error| CallToolResult::error(TOOL_ERROR_INTERNAL, error.to_string()))
}

/// Add the required argument that selects the state of a delegated tool.
pub fn with_state_param<T: JsonSchema>(mut tool: Tool, name: &str, description: &str) -> Tool {
    tool.input_schema = tool
        .input_schema
        .with_required_property::<T>(name, description);
    tool
}

/// Register the tools of a server that stay visible.
pub fn register_tools(toolset: &ToolSet, tools: Vec<Tool>) -> Result<()> {
    tools
        .into_iter()
        .try_for_each(|tool| toolset.register_schema(tool, Visibility::Always))
}

/// Register the tools of `group`, each with whether it is always visible. The
/// tools that change the state of the group always are.
pub fn register_group_tools(
    toolset: &ToolSet,
    group: &str,
    tools: Vec<(Tool, bool)>,
) -> Result<()> {
    tools.into_iter().try_for_each(|(mut tool, always)| {
        let always = always || matches!(tool.name.as_str(), "activate" | "deactivate");
        tool.name = ToolSet::qualified_name(group, &tool.name);
        let visibility = if always {
            Visibility::Always
        } else {
            Visibility::Group(group.to_owned())
        };
        toolset.register_schema(tool, visibility)
    })
}

/// Check a fixed tool list, and sort it by name as a
/// [`ToolSet`](crate::ToolSet) does.
pub fn fixed_tools(mut tools: Vec<Tool>) -> Result<Vec<Tool>> {
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools.iter().try_for_each(check_tool)?;
    match tools.windows(2).find(|pair| pair[0].name == pair[1].name) {
        Some(pair) => Err(Error::InvalidConfiguration(format!(
            "duplicate tool name `{}`",
            pair[0].name
        ))),
        None => Ok(tools),
    }
}

/// Answer `tools/list` from the outcome of [`fixed_tools`].
pub fn list_fixed_tools(
    tools: &Result<Vec<Tool>>,
    cursor: Option<Cursor>,
) -> Result<ListToolsResult> {
    refuse_cursor(cursor)?;
    Ok(ListToolsResult::new().with_tools(tools.clone()?))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schema::ToolSchema;

    /// Return the error message of a list of tools with `names`.
    fn refusal(names: &[&str]) -> String {
        let tools = names
            .iter()
            .map(|name| Tool::new(*name, ToolSchema::default()));
        match fixed_tools(tools.collect()) {
            Err(Error::InvalidConfiguration(message)) => message,
            other => panic!("expected a refusal: {other:?}"),
        }
    }

    #[test]
    fn a_fixed_list_is_sorted_and_checked() {
        let tools = ["b", "a"].map(|name| Tool::new(name, ToolSchema::default()));
        let list = list_fixed_tools(&fixed_tools(tools.into()), None).unwrap();
        let names: Vec<_> = list.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);

        assert_eq!(refusal(&["a", "b", "a"]), "duplicate tool name `a`");
        assert!(refusal(&["a b"]).contains("tool name `a b`"));
        let schema = ToolSchema(json!({
            "type": "object",
            "properties": {"n": {"type": "number", "x-mcp-header": "N"}}
        }));
        assert!(fixed_tools(vec![Tool::new("t", schema)]).is_err());
    }
}
