//! MCP client with a pre-registered OAuth client ID.
//!
//! For the MCP server of GitHub, create an OAuth app at
//! <https://github.com/settings/developers> with the callback URL
//! `http://localhost:8080/callback`, and give its ID and secret:
//!   cargo run --example oauth_client -- --scopes read:user \
//!     --endpoint https://api.githubcopilot.com/mcp/ --client-id ID \
//!     --client-secret SECRET

use std::{error::Error, sync::Arc};

use clap::Parser;
use tmcp::Client;
use tmcp_http::{
    ClientHttpExt,
    auth::{OAuth2CallbackServer, OAuth2Client, OAuth2Config, ProtectedResource},
};
use tracing::{Level, info, subscriber};
use tracing_subscriber::FmtSubscriber;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
/// CLI arguments for the OAuth client example.
struct Args {
    /// MCP server endpoint URL
    #[arg(short, long)]
    endpoint: String,

    /// OAuth client ID, registered with the redirect URL
    /// `http://localhost:PORT/callback`
    #[arg(short, long)]
    client_id: String,

    /// OAuth client secret (optional for public clients)
    #[arg(short = 's', long)]
    client_secret: Option<String>,

    /// OAuth scopes (default: those of the server)
    #[arg(long, value_delimiter = ',')]
    scopes: Vec<String>,

    /// Callback server port
    #[arg(short = 'p', long, default_value = "8080")]
    port: u16,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .finish();
    subscriber::set_global_default(subscriber).expect("setting default subscriber failed");
    let args = Args::parse();

    // snips-start: client
    // Find the authorization server of the MCP server
    let resource = ProtectedResource::discover(&args.endpoint, None).await?;
    let server = resource.authorization_server(None).await?;
    info!("The authorization server is {}", server.issuer);

    let scopes = if args.scopes.is_empty() {
        resource.scopes()
    } else {
        args.scopes
    };
    let redirect_url = format!("http://localhost:{}/callback", args.port);
    let mut config = OAuth2Config::new(
        &server,
        args.client_id,
        redirect_url,
        &resource.metadata.resource,
    )?
    .with_scopes(scopes);
    if let Some(secret) = args.client_secret {
        config = config.with_client_secret(secret);
    }
    let oauth = Arc::new(OAuth2Client::new(config)?);

    // Direct the user to the authorization server, and wait for the redirect
    let callback_server = OAuth2CallbackServer::new(args.port).await?;
    let flow = oauth.begin_authorization();
    info!("Opening the browser at {}", flow.auth_url());
    if let Err(e) = webbrowser::open(flow.auth_url().as_str()) {
        eprintln!("Failed to open the browser: {e}. Visit the URL yourself.");
    }
    let callback = callback_server.wait_for_callback(&flow).await?;
    oauth.exchange_code(flow, callback).await?;

    // Connect with the token
    let mut client = Client::new("oauth-example", "1.0.0");
    let server = client
        .connect_http_with_oauth(&args.endpoint, oauth)
        .await?;
    // snips-end: client
    info!("Connected: {:?}", server.server_info);
    for tool in client.list_tools(None).await?.tools {
        info!(
            "  - {}: {}",
            tool.name,
            tool.description.unwrap_or_default()
        );
    }
    Ok(())
}
