# Changelog

## Unreleased

This release adds the 2026-07-28 revision of MCP, and splits the library into crates. Most programs
need changes: see [Migration from 0.6.0](#migration-from-060).

### New

- **MCP 2026-07-28.** Clients and servers speak it beside 2025-11-25 and 2025-06-18, on every
  transport. All three versions are on by default. `SupportedProtocolVersions::modern_only` and
  `legacy_only` narrow the set. [docs/protocol-eras.md](docs/protocol-eras.md) explains the
  differences.
- **Subscriptions.** `Client::listen` follows the tool, prompt, and resource lists, single
  resources, and tasks. A server learns of the followed resources in
  `ServerHandler::resource_subscriptions_changed`.
- **Client input in modern requests.** `ServerCtx::elicit`, `create_message`, and `list_roots` work
  in both eras. A handler can also return an `InputRequiredResult`, so that no handler waits for the
  answer. `Server::with_state_key` lets several server processes share its signed state.
- **The Tasks extension.** `TaskStore` runs tasks, and `#[mcp_server(tasks = ..)]` connects it to a
  server. `Client::call_tool` waits for the task of a tool call. `Client::await_task`, `get_task`,
  and `cancel_task` work with a task by its ID.
- **Tool parameters in HTTP headers.** `#[mcp(header = "..")]` on a parameter, or `x-mcp-header` in
  a schema, sends the argument as an `Mcp-Param-*` header. The server checks it against the body.
- **Cache hints.** `Server::with_cache_hints` sets them for a server, and `with_cache` for one
  result.
- **Custom requests.** `Client::send_request` and `ServerHandler::custom_request` carry methods of
  your own to the server. `ServerCtx::legacy()` and `ClientHandler::custom_request` carry them to a
  legacy client. `Error::PayloadTooLarge` reports a payload over the limit of the receiver.
- **Servers without a transport.** `handle_request`, `ServerCtx::in_process`, and
  `ServerCtx::for_request` let a host call a `ServerHandler` directly.
- **Unix sockets.** `Server::serve_unix` and `Client::connect_unix`.
- **OAuth.**
  - `ProtectedResource::discover` finds the authorization server of an endpoint, also from the
    challenge in `Error::AuthorizationFailed`.
  - `OAuth2Client::begin_step_up` asks for more scopes.
  - `OAuth2Client::with_token_store` shares tokens between processes through a `TokenStore`.
  - `ClientHttpExt::connect_http_with_bearer` connects with a fixed token.
- **Contexts.** `ServerCtx::connection_closed`, `request_meta`, and `request_id` tell a handler
  about its request. `ClientCtx` has the ID and the cancellation of a server request.
- **Clients.** `Client::disconnect`, `is_connected`, `server`, `era`, and `protocol_version`.
- **Deadlines.** `ToolCall::with_timeout`, `ServerCtx::elicit_with_timeout`, and
  `ServerCtx::create_message_with_timeout` set the deadline of one request.
- **`#[tool]`** takes `description` and `input_schema` as expressions.
- **`HttpBuilder`** has `with_allowed_hosts` and `with_keep_alive`.

### Changed

- **Crates instead of features.** `tmcp-core` has the protocol types and needs no async runtime.
  `tmcp` has the clients, the servers, and the local transports. `tmcp-http` has HTTP and OAuth. No
  crate has Cargo features.
- **Description of a server.** `ServerHandler::describe` replaces `initialize`, and returns a
  `ServerDescription`. `Client::init` and the connect methods return the same type. Its
  `server_info` is optional.
- **Handlers of an HTTP server.** All modern requests share one handler. Each legacy session keeps a
  handler of its own.
- **Host names.** An HTTP server on a loopback address refuses requests whose `Host` is not a
  loopback name. Behind a proxy that keeps the public name, use `HttpBuilder::with_allowed_hosts`.
- **Declared features.** A server refuses a modern request for a feature that `describe` does not
  declare, such as tools or prompts. `#[mcp_server]` declares the tools of its `#[tool]` methods.
- **Requests.** `Client::call_tool` returns a `ToolCall`, and `Client::request` a `PendingRequest`.
  To cancel a request, drop it.
- **Tool results.** A structured result carries the same JSON as text. A tool error is a text
  message, without a code and without structured content.
- **Tool titles.** `#[tool(title = "..")]` sets the title of the tool instead of the one in its
  annotations.
- **Tool groups.** Modern clients do not see the activation tools of a `ToolSet`, because they have
  no session. `ToolSet::activate_group` works for both eras.
- **OAuth checks.** A client checks the issuer of the authorization response, binds its tokens to
  the issuer, and refuses an authorization server without PKCE S256.
- **HTTP errors.** A request that fails in the HTTP client returns `Error::Transport`, not an error
  of the server.
- **Timeouts.** A request timeout below 1 ms rounds up to 1 ms, and only zero disables the deadline.
  The deadline includes the time to send the request. `Client::with_request_timeout` also works on a
  client with a handler.
- **Shutdown.** At the end of its input, a server finishes the open requests and sends their
  responses. A client that closes cancels the open requests of the server.
- **Logs.** The transports log the kind, ID, method, error code, and size of a message, and never
  its payload.
- **Frames.** A frame of a stream transport can have up to 64 MiB, in both directions. The limit was
  16 MiB, for incoming frames only. After the handshake, an outgoing message over the limit fails
  alone, and the connection stays open: a request returns an error, an error replaces a response,
  and a notification is dropped with a log line.
- **API snapshots.** `McpApi::surface_digest` changes for every server.

### Removed

- Protocol version 2025-03-26.
- The tasks of 2025-11-25, with their requests, capabilities, and types. The Tasks extension
  replaces them.
- The callbacks `ServerHandler::pong`, `set_level`, `list_roots`, and `create_message`, and
  `ClientHandler::pong`. The library handles `ping` and log levels itself.
- `ServerCtx::cancel` and `ClientCtx::cancel`.
- The error codes `AUTHORIZATION_FAILED` and `URL_ELICITATION_REQUIRED`, and the `TOOL_ERROR_*`
  constants.
- `BearerAuthMiddleware`, `WwwAuthenticate`, and `insufficient_scope_response`.

### Migration from 0.6.0

Dependencies:

| 0.6.0                                                   | Now                                  |
| ------------------------------------------------------- | ------------------------------------ |
| Feature `http` or `auth`                                | Crate `tmcp-http`                    |
| Features `render`, `schema-validation`, and `testutils` | Always available: remove the feature |
| `tmcp::auth`                                            | `tmcp_http::auth`                    |

Servers:

| 0.6.0                                                                   | Now                                                     |
| ----------------------------------------------------------------------- | ------------------------------------------------------- |
| `ServerHandler::initialize(ctx, version, caps, info)`                   | `ServerHandler::describe(ctx)`. The client is in `ctx`. |
| `InitializeResult::new(name)`                                           | `ServerDescription::new(name)`                          |
| `.with_tools(Some(true))`, `.with_tools(None)`                          | `.with_tools_list_changed()`, `.with_tools()`           |
| `.with_prompts(..)`, `.with_resources(.., ..)`                          | The same pattern, and `.with_resources_subscribe()`     |
| `#[mcp_server(initialize_fn = ..)]`                                     | `#[mcp_server(describe_fn = ..)]`                       |
| `ServerHandler::subscribe_resource`, `unsubscribe_resource`             | `ServerHandler::resource_subscriptions_changed`         |
| `call_tool(ctx, name, args, task)`                                      | `call_tool(ctx, name, args)`                            |
| `#[tool(defaults)]`                                                     | Remove it                                               |
| `#[tool(task_support = ..)]`                                            | A `TaskStore`, and `#[mcp_server(tasks = ..)]`          |
| `ToolError::new(code, message)`                                         | `ToolError::new(message)`                               |
| `ToolError::invalid_input(message)`, `not_found`, `timeout`, `internal` | `ToolError::new(message)`                               |
| `CallToolResult::error(code, message)`                                  | `CallToolResult::error(message)`                        |
| `ServerCtx::send_progress_with_total(message, total)`                   | `send_progress_update(Some(total), Some(message))`      |
| `ToolSet::list_tools(cursor)`                                           | `ToolSet::list_tools(ctx, cursor)`                      |
| `ToolSet::activate_group(name, ctx)`, `deactivate_group`                | `activate_group(name)`, `deactivate_group(name)`        |
| `TcpServerHandle`                                                       | `ListenerHandle`                                        |
| `inspect_server_with(handler, options)`                                 | `inspect_server(handler)`                               |

Clients:

| 0.6.0                                                     | Now                                                                                          |
| --------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `Client::initialize(..)`                                  | `Client::init()`                                                                             |
| `call_tool_structured::<T>(name, args)`                   | `call_tool(name, args).structured::<T>()`                                                    |
| `call_tool_json::<T>(name, args)`                         | `call_tool(name, args).structured::<T>()`, or `CallToolResult::json`                         |
| `call_tool_with_progress(name, args, token)`              | `call_tool(name, args).with_progress_token(token)`                                           |
| `call_tool_with_task(name, args, task)`                   | `call_tool(name, args)`                                                                      |
| `request_with_timeout(request, timeout)`                  | `request(request, timeout).await?.await`                                                     |
| `request_handle`, `wait_cancellable`, `Client::cancel`    | `request(request, None)`. Drop the `PendingRequest` to cancel.                               |
| `Client::subscribe_resource(uri)`, `unsubscribe_resource` | `listen(SubscriptionFilter::default().with_resource(uri))`. Drop the subscription to end it. |
| `ClientHandler::create_message(ctx, method, params)`      | `create_message(ctx, params)`                                                                |
| `with_roots_capability(..)`, `with_elicitation_form()`    | `with_roots()`, `with_elicitation()`                                                         |
| `SpawnedServer::server_info`                              | `SpawnedServer::server`                                                                      |
| `inspect_client(&client, initialize)`                     | `inspect_client(&client)`                                                                    |
| `McpApi::initialize`                                      | `McpApi::server`                                                                             |
| `SupportedProtocolVersions::latest()`                     | `preferred()`                                                                                |
| `Error::TransportDisconnected`                            | `Error::ConnectionClosed`                                                                    |
| `Error::AuthorizationFailed(message)`                     | `Error::AuthorizationFailed { message, challenge }`                                          |
| `ElicitValue::Number(f64)`                                | `ElicitValue::Number(serde_json::Number)`                                                    |

HTTP and OAuth:

| 0.6.0                                                         | Now                                                                    |
| ------------------------------------------------------------- | ---------------------------------------------------------------------- |
| `server.http(addr).serve()`                                   | `server.http().serve(addr)`, with `ServerHttpExt`                      |
| `server.http_embed().into_router().await?`                    | `server.http().into_router()`                                          |
| `client.connect_http(url)`                                    | The same call, with `ClientHttpExt`                                    |
| `AuthConfig::with_endpoint_path(path)`                        | `HttpBuilder::with_endpoint_path(path)`                                |
| `BearerAuthLayer::new(validator, path)`                       | `BearerAuthLayer::new(&config, path)`                                  |
| `AuthorizationDiscoveryClient`                                | `ProtectedResource::discover`, `AuthorizationServerMetadata::discover` |
| `OAuth2Config { .. }`                                         | `OAuth2Config::new`                                                    |
| `OAuth2Client::register_dynamic`, `DynamicRegistrationClient` | `OAuth2Config::register`, then `OAuth2Client::new`                     |
| `wait_for_callback()`, which returns `(code, state)`          | `wait_for_callback(&flow)`, which returns an `AuthorizationCallback`   |
| `exchange_code(code, state, ..)`                              | `exchange_code(flow, callback)`                                        |
| `set_token(token)`                                            | `set_token(token.with_issuer(issuer)).await?`                          |

## v0.6.0

- Breaking: The default feature set is now empty. Enable `http`, `auth`, `render`,
  `schema-validation`, or `testutils` explicitly.
- Breaking: Initialization uses typed `ProtocolVersion` values and negotiated version sets. Use
  `with_protocol_versions`, remove the `protocol_version` macro option, and omit the version
  argument from direct `Client::initialize` calls.
- Add free-function tool delegation, composable tool groups, and `ServerHandler` delegation for
  building servers without forwarding boilerplate.
- Add typed tool-result extraction and optional reusable JSON Schema validation.
- Add client support for pre-spawned child servers and request waits without a deadline.
- Improve OAuth token lifecycle handling and loopback HTTP policy.

## v0.5.0

- Add production OAuth client/server support, including dynamic callbacks, refresh/retry,
  revocation metadata, JWT validation, and sensitive auth header handling.
- Add configurable streamable HTTP mounts, session lifecycle/replay handling, CORS policy,
  and per-session MCP connections.
- Add MCP API inspection/rendering, task tool calls, progress/logging helpers, and bridge
  request primitives.
- Add resource handler derives and harden macro codegen for receivers, generics, attrs, and tasks.
- Fix MCP wire-format/schema extension handling, codec lifecycle ordering, and client
  SSE/concurrency issues.
- Reduce hot-path cloning/JSON round-trips and expand protocol/compile-fail coverage.

## v0.4.0

- Add streamable HTTP alignment, auth discovery support, and progressive discovery for tools.
- Add flat tool argument support in macros plus new helpers for content blocks, initialization,
  and JSON text tool results.
- Fix disconnect draining, HTTP request stalls, schema and notification metadata propagation, and
  codec handling for empty lines.
- Continue internal cleanup and documentation improvements across request handling and transport
  layers.

## v0.3.0

- Initial public release
