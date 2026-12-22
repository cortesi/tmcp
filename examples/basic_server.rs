//! One MCP server over TCP, HTTP, or standard input and output.
//!
//! The `basic_client` example connects to it over TCP and HTTP.
//!
//! Usage:
//!   cargo run --example basic_server -- tcp [--host HOST] [--port PORT]
//!   cargo run --example basic_server -- http [--host HOST] [--port PORT]
//!   cargo run --example basic_server -- stdio
//!
//! Without arguments, the server runs in TCP mode on 127.0.0.1:3000.

use clap::{Parser, Subcommand};
use tmcp::{Result, Server, ToolResult, mcp_server, tool_params, tool_result};
use tmcp_http::ServerHttpExt;
use tokio::signal::ctrl_c;
use tracing::info;
use tracing_subscriber::fmt;

/// Echo tool input parameters
#[derive(Debug)]
#[tool_params]
struct EchoParams {
    /// The message to echo back
    message: String,
}

/// Echo tool response payload.
#[derive(Debug)]
#[tool_result]
struct EchoResponse {
    /// The echoed message.
    message: String,
}

/// Ping tool response payload.
#[derive(Debug)]
#[tool_result]
struct PingResponse {
    /// Ping result message.
    message: String,
}

/// Add tool response payload.
#[derive(Debug)]
#[tool_result]
struct AddResponse {
    /// Sum of the inputs.
    sum: f64,
}

/// The server, which keeps no state.
#[derive(Debug, Default)]
struct BasicServer;

#[mcp_server]
/// Echoes messages and adds numbers.
impl BasicServer {
    #[tool]
    /// Echoes back the provided message
    async fn echo(&self, params: EchoParams) -> ToolResult<EchoResponse> {
        Ok(EchoResponse {
            message: params.message,
        })
    }

    #[tool]
    /// Respond with a simple pong
    async fn ping(&self) -> ToolResult<PingResponse> {
        Ok(PingResponse {
            message: "pong".to_string(),
        })
    }

    #[tool]
    /// Add two numbers
    async fn add(&self, a: f64, b: f64) -> ToolResult<AddResponse> {
        Ok(AddResponse { sum: a + b })
    }
}

#[derive(Parser)]
#[command(name = "basic_server")]
#[command(about = "Basic MCP server with echo tool", long_about = None)]
/// CLI options for the basic server example.
struct Cli {
    #[command(subcommand)]
    /// Optional subcommand selecting server mode.
    command: Option<Commands>,
}

#[derive(Subcommand)]
/// Supported runtime modes for the server.
enum Commands {
    /// Run server in TCP mode
    Tcp {
        /// Host to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to bind to
        #[arg(short, long, default_value_t = 3000)]
        port: u16,
    },
    /// Run server in HTTP mode
    Http {
        /// Host to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to bind to
        #[arg(short, long, default_value_t = 8080)]
        port: u16,
    },
    /// Run server in stdio mode
    Stdio,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command.unwrap_or(Commands::Tcp {
        host: "127.0.0.1".to_string(),
        port: 3000,
    }) {
        Commands::Stdio => {
            // Run in stdio mode - no logging to avoid interfering with JSON-RPC
            Server::new(BasicServer::default).serve_stdio().await?;
        }
        Commands::Tcp { host, port } => {
            // Initialize logging for network modes
            fmt::init();

            let addr = format!("{host}:{port}");
            info!("Starting TCP MCP server on {}", addr);

            let handle = Server::new(BasicServer::default).serve_tcp(addr).await?;

            // Wait for Ctrl+C signal
            ctrl_c().await?;
            info!("Shutting down TCP server");

            // Gracefully stop the server
            handle.stop().await?;
        }
        Commands::Http { host, port } => {
            // Initialize logging for network modes
            fmt::init();

            let addr = format!("{host}:{port}");
            info!("Starting HTTP MCP server on {}", addr);

            let handle = Server::new(BasicServer::default).serve_http(addr).await?;

            // Wait for Ctrl+C signal
            ctrl_c().await?;
            info!("Shutting down HTTP server");

            // Gracefully stop the server
            handle.stop().await?;
        }
    }

    Ok(())
}
