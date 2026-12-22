//! A #[tool] method needs an annotated impl block.
use tmcp::{Result, schema::CallToolResult, tool};

struct Server;

impl Server {
    #[tool]
    async fn echo(&self) -> Result<CallToolResult> {
        Ok(CallToolResult::new())
    }
}

fn main() {}
