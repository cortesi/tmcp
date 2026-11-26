# Changelog

## Unreleased

- Add the 2026-07-28 revision of MCP beside the legacy revisions, on clients and servers, over
  stdio, streams, and Streamable HTTP. A dual-era version set serves and reaches peers of both
  eras. See `docs/protocol-eras.md`. The default version set stays legacy-only for now.
- Breaking: `ServerHandler::initialize` is replaced by `ServerHandler::describe`, which returns a
  `ServerDescription` for both eras. `Client::init` and the HTTP connects return a
  `ServerDescription`, whose `server_info` is optional.
- Breaking: server-to-client requests are legacy only: `ServerCtx::send_request` and `ping_client`
  move behind `ServerCtx::legacy()`. Custom methods from client to server use
  `ServerHandler::custom_request` and `Client::send_request` in both eras.
- Add `Client::listen` for subscriptions to change notifications in both eras, and
  `ServerHandler::resource_subscriptions_changed`.
- Add client input in both eras: `ServerCtx::elicit`, `create_message`, and `list_roots` hold the
  handler across retries in modern requests. Add the explicit `InputRequiredResult` API and
  `RequestStateCodec`.
- Breaking: the legacy tasks of 2025-11-25 are removed: the task requests, the task capabilities,
  `Tool.execution`, the `task` parameter of `call_tool`, and `#[tool(task_support)]`. Add the Tasks
  extension in its place, for modern requests: `TaskStore`, `ServerHandler::get_task`,
  `update_task`, and `cancel_task`, `Client::await_task`, and `Client::call_tool_response`.
- Add cache hints to modern results: `Server::with_cache_hints` and the `with_cache` builders.
- Add `x-mcp-header` support: `Tool::header_params`, `#[mcp(header = "...")]` on tool parameters
  and `#[tool_params]` fields, header mirroring in the HTTP client, and checks in the HTTP server.
- Breaking: `ToolSet::list_tools` takes the `ServerCtx`, and `ToolSetView::context` gives it to
  visibility predicates. Modern requests see no group activation tools.
- `ToolSchema::compile` bounds the depth and size of a schema. Add
  `ToolSchema::output_from_json_schema`, which keeps the generated root of an output schema.
- Breaking: `McpApi` captures a `ServerDescription` in `server` instead of an `InitializeResult` in
  `initialize`, so `surface_digest` changes for every server.
- Breaking: OAuth checks the `iss` of the authorization response (RFC 9207), and binds tokens to
  their issuer. `OAuth2Config` gains `issuer` and `iss_parameter_supported`,
  `OAuth2CallbackServer::wait_for_callback` returns an `AuthorizationCallback`, `exchange_code`
  takes it, and `set_token` returns a `Result`. Dynamic registration sends an `application_type`.
- Breaking: `AUTHORIZATION_FAILED` is `-32010`, outside the error codes that MCP reserves.
- Breaking: `Server` is `Clone`, and the hidden `from_factory` and `into_factory` hooks are gone.
- Transport logs show the kind, ID, method, error code, and size of each message, and never its
  payload. Before, the codec, the client, the server, and the HTTP transport logged whole messages
  at debug and info level. Logged method names and string IDs stop at 64 characters.
- `Client::with_request_timeout` and `Client::without_request_timeout` also apply to a client with
  a handler, and after the connect.
- Add custom requests from a server to its client: `CustomRequest`, `ServerCtx::send_request`, and
  `ClientHandler::custom_request`, with deadlines, cancellation in both directions, and payload
  limits (`Error::PayloadTooLarge`).
- `ClientCtx` gives the request ID and the cancellation of a server request. A client sends no
  response for a server request that the server cancelled.
- Add `ServerCtx::in_process`, `ServerCtx::for_request`, `ServerCtx::request_id`, and a public
  `ServerCtx::with_extensions`, and the free function `handle_request`, so that a host can drive a
  server handler without a transport.
- Add `Client::request_handle_with_timeout` for a deadline on one request.
- Add `ServerCtx::elicit_with_timeout` for the deadline of one elicitation, such as a wait for a
  person that is longer than the default deadline of the connection.
- A request timeout shorter than one millisecond rounds up to one millisecond. Before, it disabled
  the deadline, as a zero timeout does.
- The deadline of a request starts before its send, so a blocked transport counts toward it, and a
  pending response that is first polled after its deadline fails at once. A request that is dropped
  during its send releases its pending slot, and a dropped custom request sends its cancellation.
- A server sends the cancellation of an abandoned custom request through its own unbounded queue,
  so full notification and response queues no longer drop it.
- The completion of a request and its cancellation have one order: a cancellation that reaches the
  handler always suppresses the response.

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
