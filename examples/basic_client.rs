//! An MCP client for the `basic_server` example, over TCP or HTTP.
//!
//! Usage:
//!   cargo run --example basic_client -- tcp [--host HOST] [--port PORT]
//!   cargo run --example basic_client -- http [--url URL] [--token TOKEN]

use clap::{Parser, Subcommand};
use serde::Serialize;
use tmcp::{Client, Result};
use tmcp_http::ClientHttpExt;

/// The arguments of the echo tool.
#[derive(Serialize)]
struct EchoParams {
    /// The message to echo back.
    message: String,
}

/// CLI options.
#[derive(Parser)]
#[command(about = "An MCP client for the basic_server example")]
struct Cli {
    /// How to connect to the server.
    #[command(subcommand)]
    transport: Transport,
}

/// The transports of the client.
#[derive(Subcommand)]
enum Transport {
    /// Connect over TCP
    Tcp {
        /// Host to connect to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to connect to
        #[arg(short, long, default_value_t = 3000)]
        port: u16,
    },
    /// Connect over HTTP
    Http {
        /// URL to connect to
        #[arg(short, long, default_value = "http://127.0.0.1:8080")]
        url: String,
        /// Bearer token
        #[arg(short, long)]
        token: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut client = Client::new("basic-client", "0.1.0");
    let server = match Cli::parse().transport {
        Transport::Tcp { host, port } => client.connect_tcp(format!("{host}:{port}")).await?,
        Transport::Http { url, token: None } => client.connect_http(url).await?,
        Transport::Http {
            url,
            token: Some(token),
        } => client.connect_http_with_bearer(url, token).await?,
    };
    // A server of revision 2026-07-28 may leave out its name.
    if let Some(info) = server.server_info {
        println!("Connected to {} {}", info.name, info.version);
    }

    let tools = client.list_tools(None).await?.tools;
    for tool in &tools {
        println!(
            "  {}: {}",
            tool.name,
            tool.description.as_deref().unwrap_or_default()
        );
    }

    if tools.iter().any(|tool| tool.name == "echo") {
        let params = EchoParams {
            message: "Hello from tmcp!".to_owned(),
        };
        let result = client.call_tool("echo", params).await?;
        println!("echo: {}", result.text().unwrap_or_default());
    }
    Ok(())
}
