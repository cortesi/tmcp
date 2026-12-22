//! A tool that returns a `Result` must return a response of the protocol.
#![allow(unused_imports)]
use tmcp::{Result, mcp_server, tool};

struct Server;

#[mcp_server]
impl Server {
    #[tool]
    async fn echo(&self) -> Result<String> {
        Ok(String::new())
    }
}

fn main() {}
