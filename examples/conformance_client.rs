//! The client that the MCP conformance suite tests, over HTTP.
//!
//! The suite starts one server for each scenario and runs this program with
//! the URL of that server. The scenario decides what the client does: use
//! everything that the server offers, make the calls that the suite asks for,
//! or sign in with OAuth 2.1 first.
//!
//! Run with:
//!   npx @modelcontextprotocol/conformance client \
//!     --command target/debug/examples/conformance_client

use std::{env, error::Error as StdError, io, result::Result as StdResult, sync::Arc};

use async_trait::async_trait;
use clap::Parser;
use reqwest::{header::LOCATION, redirect::Policy};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tmcp::{
    AuthChallenge, Client, ClientCtx, ClientHandler, Error, Result,
    schema::{ClientCapabilities, ElicitRequestParams, ElicitResult, ElicitValue, Tool},
};
use tmcp_http::{
    ClientHttpExt,
    auth::{AuthorizationCallback, ClientMetadata, OAuth2Client, OAuth2Config, ProtectedResource},
};

/// Where the authorization server sends the user back to. The suite only
/// reads the redirect, so nothing listens here.
const REDIRECT_URL: &str = "http://localhost:3000/callback";
/// The client ID metadata document, whose URL is the ID of this client.
const CLIENT_ID_DOCUMENT: &str = "https://conformance-test.local/client-metadata.json";
/// How often the client asks for authorization before it gives up. A server
/// that refuses each new token must not keep the user in a loop.
const MAX_AUTHORIZATIONS: usize = 3;

/// A user who accepts every form with its default values.
struct AcceptingUser;

#[async_trait]
impl ClientHandler for AcceptingUser {
    async fn elicit(&self, _ctx: &ClientCtx, params: ElicitRequestParams) -> Result<ElicitResult> {
        let ElicitRequestParams::Form(form) = params else {
            return Ok(ElicitResult::decline());
        };
        let mut content = Vec::new();
        for (name, field) in form.requested_schema.properties {
            let field = json!(field);
            // A field without a default stays empty, except for a yes or no.
            let value = match field.get("default") {
                Some(default) => serde_json::from_value(default.clone())?,
                None if field["type"] == "boolean" => ElicitValue::Boolean(true),
                None => continue,
            };
            content.push((name, value));
        }
        Ok(ElicitResult::accept(content))
    }
}

/// What the suite tells the client about the scenario.
#[derive(Default, Deserialize)]
struct Scenario {
    /// The tool calls to make.
    #[serde(default, rename = "toolCalls")]
    tool_calls: Vec<ToolCall>,
    /// The client that the authorization server already knows.
    #[serde(flatten)]
    registered: Option<RegisteredClient>,
}

/// One tool call to make.
#[derive(Deserialize)]
struct ToolCall {
    /// The name of the tool.
    name: String,
    /// The arguments of the call.
    arguments: Value,
}

/// The credentials of a client that was registered by hand.
#[derive(Deserialize)]
struct RegisteredClient {
    /// The ID of the client.
    client_id: String,
    /// The secret of the client.
    client_secret: String,
    /// The authorization server that issued the credentials.
    issuer: String,
}

/// Connect to the server at `url`, with `oauth` when it needs authorization.
async fn connect(url: &str, oauth: Option<Arc<OAuth2Client>>) -> Result<Client<AcceptingUser>> {
    let mut client = Client::new("conformance-client", env!("CARGO_PKG_VERSION"))
        .with_capabilities(ClientCapabilities::default().with_elicitation())
        .with_handler(AcceptingUser);
    match oauth {
        Some(oauth) => client.connect_http_with_oauth(url, oauth).await?,
        None => client.connect_http(url).await?,
    };
    Ok(client)
}

/// Use everything that the server offers: call each tool, read each
/// resource, and get each prompt.
async fn use_everything(client: &Client<AcceptingUser>) -> Result<()> {
    let capabilities = client
        .server()
        .map(|server| server.capabilities.clone())
        .unwrap_or_default();
    if capabilities.tools.is_some() {
        for tool in client.list_tools(None).await?.tools {
            let arguments = example_arguments(&tool);
            let result = client.call_tool(tool.name.as_str(), arguments).await?;
            println!("{}: {}", tool.name, result.all_text());
        }
    }
    if capabilities.resources.is_some() {
        for resource in client.list_resources(None).await?.resources {
            let result = client.read_resource(resource.uri.as_str()).await?;
            println!("{}: {} contents", resource.uri, result.contents.len());
        }
    }
    if capabilities.prompts.is_some() {
        for prompt in client.list_prompts(None).await?.prompts {
            let result = client.get_prompt(prompt.name.as_str(), None).await?;
            println!("{}: {} messages", prompt.name, result.messages.len());
        }
    }
    Ok(())
}

/// Return an example value for each argument that `tool` requires.
fn example_arguments(tool: &Tool) -> Map<String, Value> {
    let schema = &tool.input_schema;
    let required = schema.required().unwrap_or_default();
    let example = |name: &str| match schema.properties()?.get(name)?["type"].as_str()? {
        "integer" | "number" => Some(json!(2)),
        "boolean" => Some(json!(true)),
        "string" => Some(json!("example")),
        _ => None,
    };
    required
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), example(name)?)))
        .collect()
}

/// Send the input schema of the first tool back to the server, to show that
/// it arrived whole.
async fn echo_schema(client: &Client<AcceptingUser>) -> Result<()> {
    let tools = client.list_tools(None).await?.tools;
    let tool = tools
        .iter()
        .find(|tool| tool.name == "json_schema_2020_12_tool")
        .ok_or_else(|| Error::ToolNotFound("json_schema_2020_12_tool".to_owned()))?;
    let arguments = json!({"schema": tool.input_schema});
    client.call_tool("json_schema_echo", arguments).await?;
    Ok(())
}

/// Use a server that needs authorization. Each refusal says what the server
/// needs: a first token, another authorization server, or more scopes.
async fn use_protected(url: &str, registered: Option<&RegisteredClient>) -> Result<()> {
    let mut oauth = None;
    for _ in 0..MAX_AUTHORIZATIONS {
        match visit(url, oauth.clone()).await {
            Err(Error::AuthorizationFailed { challenge, .. }) => {
                oauth = Some(authorize(url, challenge.as_deref(), oauth, registered).await?);
            }
            outcome => return outcome,
        }
    }
    visit(url, oauth).await
}

/// Connect to a server and use everything that it offers.
async fn visit(url: &str, oauth: Option<Arc<OAuth2Client>>) -> Result<()> {
    use_everything(&connect(url, oauth).await?).await
}

/// Get a token for the server at `url` as its `challenge` asks. The OAuth
/// client in `current` stays in use while the authorization server is the
/// same, and steps up to the scopes of the challenge.
async fn authorize(
    url: &str,
    challenge: Option<&AuthChallenge>,
    current: Option<Arc<OAuth2Client>>,
    registered: Option<&RegisteredClient>,
) -> Result<Arc<OAuth2Client>> {
    let resource = ProtectedResource::discover(url, challenge).await?;
    // The credentials of a registered client are only for their issuer.
    let issuer = registered.map(|registered| registered.issuer.as_str());
    let server = resource.authorization_server(issuer).await?;
    let audience = &resource.metadata.resource;
    let oauth = match (current, registered) {
        (Some(oauth), _) if oauth.config().issuer.as_ref() == Some(&server.issuer) => oauth,
        (_, Some(registered)) => {
            let config = OAuth2Config::new(&server, &registered.client_id, REDIRECT_URL, audience)?
                .with_client_secret(&registered.client_secret)
                .with_scopes(resource.scopes());
            Arc::new(OAuth2Client::new(config)?)
        }
        (_, None) => {
            let metadata = ClientMetadata::new("conformance-client", REDIRECT_URL)
                .with_client_id(CLIENT_ID_DOCUMENT)
                .with_scopes(&resource.scopes());
            let config = OAuth2Config::register(&server, &metadata, audience).await?;
            Arc::new(OAuth2Client::new(config)?)
        }
    };
    let flow = oauth.begin_step_up(&resource.challenge_scopes);
    let callback = grant(flow.auth_url().as_str())
        .await
        .map_err(|error| Error::authorization_failed(error.to_string()))?;
    oauth.exchange_code(flow, callback).await?;
    Ok(oauth)
}

/// Visit the authorization URL in place of the user's browser. The server of
/// the suite grants access at once, with a redirect that carries the code.
async fn grant(auth_url: &str) -> ProgramResult<AuthorizationCallback> {
    let browser = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()?;
    let response = browser.get(auth_url).send().await?;
    let redirect = response
        .headers()
        .get(LOCATION)
        .ok_or("the authorization server did not redirect")?;
    Ok(redirect.to_str()?.parse()?)
}

/// A result of the program itself.
type ProgramResult<T> = StdResult<T, Box<dyn StdError>>;

/// Command-line arguments.
#[derive(Parser)]
#[command(about = "MCP client for the client scenarios of the conformance suite")]
struct Args {
    /// The URL of the server, which the suite appends to the command
    url: String,
}

#[tokio::main]
async fn main() -> ProgramResult<()> {
    tracing_subscriber::fmt().with_writer(io::stderr).init();
    let Args { url } = Args::parse();
    let name = env::var("MCP_CONFORMANCE_SCENARIO").unwrap_or_default();
    let scenario: Scenario = match env::var("MCP_CONFORMANCE_CONTEXT") {
        Ok(context) => serde_json::from_str(&context)?,
        Err(_) => Scenario::default(),
    };

    if name.starts_with("auth/") {
        return Ok(use_protected(&url, scenario.registered.as_ref()).await?);
    }
    let client = connect(&url, None).await?;
    match name.as_str() {
        // The checks need only the requests that a listing makes.
        "request-metadata" | "json-schema-ref-no-deref" => {
            client.list_tools(None).await?;
        }
        "json-schema-2020-12-preservation" => echo_schema(&client).await?,
        "http-custom-headers" => {
            // The listing tells the client which arguments go into headers.
            client.list_tools(None).await?;
            for call in scenario.tool_calls {
                client.call_tool(call.name, call.arguments).await?;
            }
        }
        _ => use_everything(&client).await?,
    }
    Ok(())
}
