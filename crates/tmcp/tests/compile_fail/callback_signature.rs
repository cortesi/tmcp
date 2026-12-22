//! A callback must have the signature of the handler method it implements.
#![allow(unused_imports)]
use tmcp::{Result, ServerCtx, mcp_server, schema::ReadResourceResult};

struct Server;

#[mcp_server(read_resource_fn = read)]
impl Server {
    async fn read(&self, _ctx: &ServerCtx, _uri: &str) -> Result<ReadResourceResult> {
        Ok(ReadResourceResult::new())
    }
}

fn main() {}
