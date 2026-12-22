![Discord](https://img.shields.io/discord/1381424110831145070?style=flat-square&logo=rust&link=https%3A%2F%2Fdiscord.gg%2FfHmRmuBDxF)
[![Crates.io](https://img.shields.io/crates/v/tmcp)](https://crates.io/crates/tmcp)
[![docs.rs](https://img.shields.io/docsrs/tmcp)](https://docs.rs/tmcp)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

# tmcp

tmcp is a Rust library for clients and servers of the
[Model Context Protocol](https://modelcontextprotocol.io) (MCP). It runs on Tokio.

- **Protocol versions**: 2026-07-28, 2025-11-25, and 2025-06-18, on clients and servers. By
  default, each side supports all three. See [Protocol versions](#protocol-versions).
- **Transports**: standard input and output, TCP, Unix sockets, any pair of Tokio streams, and
  streamable HTTP.
- **Server features**: tools, resources, prompts, completion, progress, logging, client input, and
  the Tasks extension.
- **Authorization over HTTP**: OAuth 2.1 for clients, and bearer tokens for servers.

[CHANGELOG.md](CHANGELOG.md) lists the changes, with a migration table from 0.6.0.

## Quick start

A server needs `tmcp` and Tokio. The client below also needs `serde` and `serde_json`.

```sh
cargo add tmcp
cargo add tokio --features macros,rt-multi-thread,process
cargo add serde --features derive
cargo add serde_json
```

### A server

`#[mcp_server]` turns each `#[tool]` method into a tool. The doc comments become the descriptions
of the tools and their arguments. The doc comment of the `impl` block becomes the instructions of
the server, which a host can give to its model.

<!-- snips: ./examples/weather_server.rs -->
```rust
//! An MCP server with one tool, over standard input and output.
//!
//! The `weather_client` example starts this server.

use tmcp::{Result, Server, ToolError, ToolResult, mcp_server, tool_params, tool_result};

/// The arguments of the weather tool. The doc comments of the fields go into
/// the input schema.
#[tool_params]
struct WeatherParams {
    /// City name to query.
    city: String,
}

/// The structured result of the weather tool.
#[tool_result]
struct Weather {
    /// Temperature in degrees Celsius.
    temperature_c: f64,
    /// Human-readable conditions.
    conditions: String,
}

/// The server. The factory in `main` makes one for each connection.
#[derive(Default)]
struct WeatherServer;

/// Reports the weather of a few cities.
#[mcp_server]
impl WeatherServer {
    /// Get the current weather of a city.
    #[tool(read_only)]
    async fn get_weather(&self, params: WeatherParams) -> ToolResult<Weather> {
        match params.city.as_str() {
            "Dunedin" => Ok(Weather {
                temperature_c: 11.5,
                conditions: "Partly cloudy".to_owned(),
            }),
            city => Err(ToolError::new(format!("no weather station in {city}"))),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    Server::new(WeatherServer::default).serve_stdio().await
}

```

Standard output carries the protocol messages, so do not print to it. Send logs to standard error
or to a file.

### A client

This client starts the server as a child process:

<!-- snips: ./examples/weather_client.rs -->
```rust
//! An MCP client that starts the `weather_server` example and calls its tool.
//!
//! Usage:
//!   cargo build --example weather_server
//!   cargo run --example weather_client -- target/debug/examples/weather_server

use std::env;

use serde::Deserialize;
use serde_json::json;
use tmcp::{Client, Error, Result};
use tokio::process::Command;

/// The part of the tool result that this client reads.
#[derive(Deserialize)]
struct Weather {
    /// Temperature in degrees Celsius.
    temperature_c: f64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let server = env::args()
        .nth(1)
        .ok_or_else(|| Error::InvalidConfiguration("give the path of the server".into()))?;

    let mut client = Client::new("weather-client", "0.1.0");
    let mut spawned = client.connect_process(Command::new(server)).await?;

    for tool in client.list_tools(None).await?.tools {
        println!("{}: {}", tool.name, tool.description.unwrap_or_default());
    }

    // The arguments are any value that serializes to a JSON object.
    let call = client.call_tool("get_weather", json!({ "city": "Dunedin" }));
    let weather: Weather = call.structured().await?;
    println!("Dunedin: {} °C", weather.temperature_c);

    client.disconnect().await;
    spawned.process.wait().await?;
    Ok(())
}

```

Run both from a checkout of this repository:

```sh
cargo build --example weather_server
cargo run --example weather_client -- target/debug/examples/weather_server
```

## Tools

A tool method takes these parameters, all of them optional and in this order:

- `ctx: &ServerCtx` gives the request, its cancellation, and the client.
- One struct with `#[tool_params]` holds the arguments. Two or more plain parameters, such as
  `a: f64, b: f64`, also work. For one plain parameter, write `#[tool(flat)]`.

A tool returns `ToolResult<T>`. `T` is a struct with `#[tool_result]`, which also gives the tool an
output schema, or a `CallToolResult`. The model sees a `ToolError` as a failed call. The `?`
operator converts a `tmcp::Error` into a `ToolError`.

The [`long_tool`](examples/long_tool.rs) example reports progress and handles cancellation.
Implement `ServerHandler` instead of the macro for prompts, completion, or a tool list that is not
known at compile time.

## Client input

A tool can ask the user for input while it runs:

<!-- snips: ./examples/client_input.rs#server -->
```rust
/// Greet the user by name.
#[tool]
async fn greet(&self, ctx: &ServerCtx) -> ToolResult<CallToolResult> {
    let form = ElicitSchema::new().with_required("name", StringSchema::new());
    let answer = ctx
        .elicit(ElicitRequestParams::form("What is your name?", form))
        .await?;
    // The content is absent when the user declines.
    let content = answer.content.unwrap_or_default();
    let greeting = match content.get("name") {
        Some(ElicitValue::String(name)) => format!("Hello, {name}!"),
        _ => "Hello, whoever you are!".to_owned(),
    };
    Ok(CallToolResult::new().with_text_content(greeting))
}
```

The client answers with its handler. It declares the capability with
`with_capabilities(ClientCapabilities::default().with_elicitation())`, and sets the handler with
`with_handler`:

<!-- snips: ./examples/client_input.rs#client -->
```rust
/// Answers the server in place of a user.
struct Answers(HashMap<String, ElicitValue>);

#[async_trait]
impl ClientHandler for Answers {
    async fn elicit(&self, _ctx: &ClientCtx, params: ElicitRequestParams) -> Result<ElicitResult> {
        match params {
            ElicitRequestParams::Form(_) => Ok(ElicitResult::accept(self.0.clone())),
            _ => Ok(ElicitResult::decline()),
        }
    }
}
```

An ask waits 30 seconds for its answer. `ServerCtx::elicit_with_timeout` sets another deadline.

## Resources and subscriptions

A server lists and reads its resources with callbacks, and announces each change:

<!-- snips: ./examples/resources.rs#server -->
```rust
/// A server with one note.
#[derive(Default)]
struct Notes {
    /// The text of the note.
    text: Mutex<String>,
}

#[mcp_server(
    describe_fn = describe,
    resources_fn = list_resources,
    read_resource_fn = read_resource
)]
impl Notes {
    /// Declare the tool, and a resource that clients can subscribe to.
    async fn describe(&self, _ctx: &ServerCtx) -> Result<ServerDescription> {
        Ok(ServerDescription::new("notes")
            .with_tools()
            .with_resources_subscribe())
    }

    /// List the note.
    async fn list_resources(
        &self,
        _ctx: &ServerCtx,
        _cursor: Option<Cursor>,
    ) -> Result<ListResourcesResult> {
        Ok(ListResourcesResult::new().with_resource(Resource::new("Today", NOTE)))
    }

    /// Return the text of the note.
    async fn read_resource(&self, _ctx: &ServerCtx, uri: String) -> Result<ReadResourceResult> {
        if uri != NOTE {
            return Err(Error::ResourceNotFound { uri });
        }
        let text = self.text.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(ReadResourceResult::new().with_text(uri, text.clone()))
    }

    /// Replace the text of the note.
    #[tool(flat)]
    async fn write(&self, ctx: &ServerCtx, text: String) -> ToolResult<CallToolResult> {
        *self.text.lock().unwrap_or_else(PoisonError::into_inner) = text;
        // This reaches the clients that follow the note.
        ctx.notify(ServerNotification::resource_updated(NOTE))?;
        Ok(CallToolResult::new().with_text_content("written"))
    }
}
```

A client follows the resource with `Client::listen`:

<!-- snips: ./examples/resources.rs#client -->
```rust
let filter = SubscriptionFilter::default().with_resource(NOTE);
let mut changes = client.listen(filter).await?;
client
    .call_tool("write", serde_json::json!({ "text": "Buy milk" }))
    .await?;
// `None` ends a subscription that the server closed.
if let Some(change) = changes.next().await {
    println!("{:?}", change?);
    println!("{:?}", client.read_resource(NOTE).await?.contents);
}
```

## Tasks

With the Tasks extension, a server answers a tool call with a task, and the client polls for the
result. The extension needs protocol version 2026-07-28 and a client that declares it. A server
gives other clients the result directly:

<!-- snips: ./examples/task_probe_server.rs#server -->
```rust
/// Task probe server state.
struct TaskProbeServer {
    /// The tasks of the server.
    tasks: TaskStore,
}

#[mcp_server(name = "task_probe_server", tasks = tasks)]
/// MCP server exposing a task probe tool.
impl TaskProbeServer {
    #[tool]
    /// Run a probe, as a task when the client accepts tasks.
    async fn task_probe(
        &self,
        context: &ServerCtx,
        params: ProbeParams,
    ) -> Result<CallToolResponse> {
        if !context.accepts_tasks() {
            info!("the client accepts no task");
            return Ok(probe_result(&params.token).into());
        }
        let task = self
            .tasks
            .spawn(context, move |task| run_probe(task, params))?;
        Ok(task.into())
    }
}

/// Run the work of one probe task.
async fn run_probe(task: TaskHandle, params: ProbeParams) -> Result<CallToolResult> {
    task.set_status_message("Probe task accepted");
    if params.confirm {
        let question = format!("Complete probe {}?", params.token);
        let answer = task
            .elicit(ElicitRequestParams::form(question, ElicitSchema::new()))
            .await?;
        info!("the user answered with {:?}", answer.action);
        if answer.action != ElicitAction::Accept {
            return Ok(CallToolResult::error("the user did not confirm the probe"));
        }
    }
    Ok(probe_result(&params.token))
}
```

A `tmcp` client declares the extension with `ClientCapabilities::with_tasks`. `client.call_tool(..)`
then waits for the task and returns its result. `client.call_tool(..).response()` returns the task
instead.

## HTTP and authorization

The `tmcp-http` crate adds HTTP to `Server` and `Client`:

```sh
cargo add tmcp-http
```

`Server::serve_http("127.0.0.1:8080")` serves without authorization. This server accepts requests
only with a valid bearer token:

<!-- snips: ./examples/oauth_server.rs#server -->
```rust
/// Checks the tokens of the application.
struct Sessions;

#[async_trait]
impl TokenValidator for Sessions {
    async fn validate(&self, token: &str) -> StdResult<AuthInfo, AuthError> {
        // Look the token up in a database here.
        if token != "demo-token" {
            return Err(AuthError::Invalid);
        }
        Ok(AuthInfo {
            subject: "ada@example.com".to_owned(),
            scopes: ["notes".to_owned()].into(),
            audiences: Vec::new(),
            extra: serde_json::Value::Null,
        })
    }
}

/// A server that knows its user.
struct AppServer;

#[mcp_server]
impl AppServer {
    /// Return the name of the user.
    #[tool(read_only)]
    async fn whoami(&self, ctx: &ServerCtx) -> ToolResult<CallToolResult> {
        let user = ctx
            .extensions()
            .get::<AuthInfo>()
            .ok_or_else(|| Error::InternalError("no authorization".into()))?;
        Ok(CallToolResult::new().with_text_content(user.subject.clone()))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    fmt::init();

    // The public URL of the server goes into its metadata and its challenges.
    let auth = AuthConfig::new("http://127.0.0.1:8080", Arc::new(Sessions)).with_scopes(["notes"]);
    let handle = Server::new(|| AppServer)
        .http()
        .with_endpoint_path("/mcp")
        .with_auth(&auth)
        .serve("127.0.0.1:8080")
        .await?;
    handle.join().await
}
```

A server on a loopback address refuses requests for other host names. Behind a proxy that keeps the
public `Host` header, list the public name with `HttpBuilder::with_allowed_hosts`.

All requests of protocol version 2026-07-28 to an HTTP server share one handler. Do not keep the
state of one client in it.

A client that has a token connects with `connect_http_with_bearer`. To get a token for a
pre-registered client ID, use the OAuth flow:

<!-- snips: ./examples/oauth_client.rs#client -->
```rust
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
```

`connect_http_with_oauth` refreshes the token when necessary. The
[`dynamic_registration`](examples/dynamic_registration.rs) example starts from the server URL alone.

## Tools outside the server type

A tool can be a free function. Its first parameter is shared state, which one method of the server
finds for each call:

```rust
/// Read one item from the selected workspace.
#[tool]
async fn read_item(state: &Workspace, params: ReadParams) -> ToolResult<ReadResult> {
    state.read(params).await
}

#[mcp_server(
    tools = [read_item],
    tool_state_fn = resolve_workspace,
    tool_state_param = (workspace_id: String, "Workspace identifier."),
)]
impl AppServer {
    async fn resolve_workspace(
        &self,
        arguments: Option<&tmcp::Arguments>,
    ) -> ToolResult<Arc<Workspace>> {
        let id = arguments
            .and_then(|arguments| arguments.get::<String>("workspace_id"))
            .ok_or_else(|| ToolError::new("workspace_id is required"))?;
        self.workspace(&id)
    }
}
```

`tool_state_param` adds one required argument to the schema of each function in `tools`. The method
receives the arguments before tmcp decodes them for the function.

`#[delegate_server_handler(self.inner)]` on a `ServerHandler` implementation forwards each method
that the implementation leaves out to another handler.

## Protocol versions

MCP 2026-07-28 has no handshake and no session, and its server cannot send requests to the client.
The earlier versions have all three. tmcp calls them the modern and the legacy era. Each side finds
the era of its peer, and the code of the examples above is the same for both.
[docs/protocol-eras.md](docs/protocol-eras.md) lists the differences.

`with_protocol_versions` narrows the versions of a `Client` or a `Server`:

```rust
use tmcp::schema::SupportedProtocolVersions;

let server = Server::new(WeatherServer::default)
    .with_protocol_versions(SupportedProtocolVersions::modern_only());
```

## Crates

| Crate         | Content                                                                         |
| ------------- | ------------------------------------------------------------------------------- |
| `tmcp`        | Clients, servers, and local transports. It re-exports the next two crates.       |
| `tmcp-core`   | The protocol types, without a runtime. It compiles for `wasm32-unknown-unknown`. |
| `tmcp-macros` | The macros. Use them through `tmcp`.                                            |
| `tmcp-http`   | The HTTP transport, and OAuth.                                                  |

No crate has Cargo features.

## Examples

| Example | Subject |
| --- | --- |
| [`weather_server`](examples/weather_server.rs), [`weather_client`](examples/weather_client.rs) | One tool over standard input and output |
| [`basic_server`](examples/basic_server.rs), [`basic_client`](examples/basic_client.rs) | One server over TCP, HTTP, or standard input and output |
| [`long_tool`](examples/long_tool.rs) | Progress, cancellation, and deadlines |
| [`client_input`](examples/client_input.rs) | A tool that asks the user |
| [`resources`](examples/resources.rs) | A resource and a subscription |
| [`task_probe_server`](examples/task_probe_server.rs) | The Tasks extension |
| [`oauth_server`](examples/oauth_server.rs) | Bearer tokens on a server |
| [`oauth_client`](examples/oauth_client.rs), [`dynamic_registration`](examples/dynamic_registration.rs) | The OAuth flow of a client |
| [`progressive_server`](examples/progressive_server.rs), [`progressive_visibility`](examples/progressive_visibility.rs) | Tool lists that change |
| [`conformance_server`](examples/conformance_server.rs), [`conformance_client`](examples/conformance_client.rs) | The programs for the MCP conformance suite |

## Community

Ask questions and propose changes on [Discord](https://discord.gg/fHmRmuBDxF).
