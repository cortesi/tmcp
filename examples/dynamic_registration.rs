//! MCP client that finds the authorization server of an MCP server, registers
//! with it, and connects.

use std::{error::Error, sync::Arc};

use clap::Parser;
use tmcp::{Client, Error as McpError};
use tmcp_http::{
    ClientHttpExt,
    auth::{ClientMetadata, OAuth2CallbackServer, OAuth2Client, OAuth2Config, ProtectedResource},
};
use tracing::{Level, info, subscriber};
use tracing_subscriber::FmtSubscriber;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
/// Command-line arguments.
struct Args {
    /// MCP server endpoint URL
    #[arg(short, long)]
    endpoint: String,

    /// Client name for registration
    #[arg(short = 'n', long, default_value = "MCP Dynamic Client")]
    client_name: String,

    /// URL of the client ID metadata document of this client, if it has one
    #[arg(long)]
    client_id_document: Option<String>,

    /// OAuth callback port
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

    // Ask the server what it needs. It refuses with a challenge.
    let mut client = Client::new("dynamic-registration-example", "1.0.0");
    let challenge = match client.connect_http(&args.endpoint).await {
        Ok(_) => {
            info!("The server needs no authorization");
            return Ok(());
        }
        Err(McpError::AuthorizationFailed { challenge, .. }) => challenge,
        Err(error) => return Err(error.into()),
    };
    let resource = ProtectedResource::discover(&args.endpoint, challenge.as_deref()).await?;
    let server = resource.authorization_server(None).await?;
    info!("The authorization server is {}", server.issuer);

    // Identify this client to the authorization server
    let redirect_url = format!("http://localhost:{}/callback", args.port);
    let mut metadata =
        ClientMetadata::new(&args.client_name, redirect_url).with_scopes(&resource.scopes());
    if let Some(url) = args.client_id_document {
        metadata = metadata.with_client_id(url);
    }
    let config = OAuth2Config::register(&server, &metadata, &resource.metadata.resource).await?;
    info!("The client ID is {}", config.client_id);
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
    let mut client = Client::new("dynamic-registration-example", "1.0.0");
    let server = client
        .connect_http_with_oauth(&args.endpoint, oauth)
        .await?;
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
