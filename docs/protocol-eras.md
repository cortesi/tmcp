# Protocol eras

tmcp speaks two eras of the Model Context Protocol, on clients and servers.

- **Legacy**: 2025-11-25 and 2025-06-18. A connection starts with `initialize` and has a session.
  The server can send requests to the client.
- **Modern**: 2026-07-28. There is no handshake and no session. Each request carries its protocol
  version, client capabilities, client software, and log level in `_meta`. The server cannot send
  requests to the client.

One program can support both eras at the same time. It then talks to old and new peers, and a relay
can connect a peer of one era to a peer of the other.

## Choosing the versions

`Client::with_protocol_versions` and `Server::with_protocol_versions` take a
`SupportedProtocolVersions`, in order of preference.

| Set                                        | Versions                               |
| ------------------------------------------ | -------------------------------------- |
| `SupportedProtocolVersions::default()`     | 2026-07-28, 2025-11-25, and 2025-06-18 |
| `SupportedProtocolVersions::modern_only()` | 2026-07-28                             |
| `SupportedProtocolVersions::legacy_only()` | 2025-11-25 and 2025-06-18              |
| `SupportedProtocolVersions::new([..])`     | The versions that you give             |

Clients and servers have the same default. Narrow the set only for a reason, for example:

- A client that depends on requests from its server needs `legacy_only()`.
- `modern_only()` shows what breaks in a program without the legacy era.

## How each side finds the era

**Servers** choose the era of each request.

- A request whose `_meta` has `io.modelcontextprotocol/protocolVersion` is modern. A version that
  the server does not support gets the error `-32022`, which lists the supported versions.
- `initialize` starts a legacy session. The later requests of the session are legacy.
- A server without a modern version acts as a server of 2025-11-25. It ignores the modern `_meta`
  and answers `server/discover` with `-32601`, so a client falls back to `initialize`.

**Clients** find the era when they connect, in `Client::init`.

1. A client with a modern version sends `server/discover`. A result with a shared modern version
   makes the connection modern. After `-32022`, the client tries a shared version once more.
2. Any other answer, or none in time, means a legacy server. A client with a legacy version then
   sends `initialize`. A client without one fails.
3. The probe of `connect_process` and `connect_child` waits for the request timeout, because a
   command can take long to start. Other connections wait 10 seconds, or the request timeout if
   that is shorter. `Client::with_discovery_timeout` sets another time.

Some legacy servers exit on any request before `initialize`. `Client::connect_process` starts such a
command once more, and uses the legacy handshake.

`Client::era`, `Client::protocol_version`, and `ServerCtx::era` report the result.

## The common API

These APIs work in both eras.

| API                                                     | Use                                           |
| ------------------------------------------------------- | --------------------------------------------- |
| `ServerHandler::describe`, `ServerDescription`          | The identity and the capabilities of a server |
| `ServerHandler::on_connect`, `RequestContext`           | What the server knows about its client        |
| `Client::call_tool`, `Client::request`                  | Tool calls and other requests                 |
| `ServerCtx::elicit`, `create_message`, `list_roots`     | Client input, while the handler waits         |
| `InputRequiredResult`, `ServerCtx::input`               | Client input, without a handler that waits    |
| `ServerHandler::custom_request`, `Client::send_request` | Custom methods, from client to server         |
| `Client::listen`, `resource_subscriptions_changed`      | Change notifications                          |
| `Client::set_level`                                     | The log level of later requests               |
| `Client::server`, `McpApi`                              | What a client knows about its server          |

### Client input

In a legacy session, `ServerCtx::elicit` sends `elicitation/create` to the client and waits for the
answer. In a modern request, the server keeps the handler and answers the request with an
`input_required` result. The client then sends the request again with the answers, and the handler
goes on. `Client` does this without help from the application: it asks its `ClientHandler`, at most
32 times for one request (`Client::with_input_rounds`).

The handler waits in one process, so the second request must reach that process. A server behind a
load balancer uses `InputRequiredResult` instead:

- The handler returns the result with its questions and, with `with_state`, its own state.
- On the next request the handler runs from the start, and reads the answers with
  `ServerCtx::input` and the state with `ServerCtx::input_state`.
- tmcp signs the state. The client can read it, but cannot change it. Give all instances the same
  key with `Server::with_state_key`.

In a legacy session, tmcp sends the questions of an `InputRequiredResult` as requests, and runs the
handler again.

## APIs of one era

| Legacy only                                         | Modern alternative                                        |
| --------------------------------------------------- | --------------------------------------------------------- |
| `ServerCtx::legacy()` with `send_request`           | `ServerHandler::custom_request`, from client to server    |
| `ServerCtx::legacy()` with `ping`                   | None                                                      |
| `ServerCtx::legacy()` with `notify`                 | None: logs and progress belong to a request               |
| `ClientHandler::custom_request`                     | `Client::send_request`                                    |
| Activation tools of `ToolSet` groups                | `ToolSet::activate_group`, by the operator of the server  |

| Modern only                                         | Legacy behavior                                           |
| --------------------------------------------------- | --------------------------------------------------------- |
| `TaskStore`, and the other parts of the Tasks extension | `ServerCtx::accepts_tasks` is false. Return the result. |
| `Server::with_cache_hints`, `with_cache`            | Results carry no hints                                    |
| `#[mcp(header = "..")]` on tool parameters          | Requests carry no `Mcp-Param-*` headers                   |

The tasks of 2025-11-25 are not supported.

## Behavior that differs

- **Capabilities of the client.** In a modern request, `ServerCtx::elicit`, `create_message`, and
  `list_roots` fail with `-32021` when the client did not declare the capability. In a legacy
  session, the server sends the request anyway.
- **Capabilities of the server.** A modern request for a feature that `describe` leaves out gets
  `-32601`. In a legacy session, the request reaches the handler.
- **Change notifications.** A modern client receives them only through `Client::listen`. A legacy
  client receives list changes on the connection, and `Client::listen` selects from these.
- **Log messages.** A modern client receives them only after `Client::set_level`. A legacy client
  receives all of them until it sets a level.
- **Ping.** `Client::ping` sends `server/discover` to a modern server.
- **Missing resources.** The error code is `-32602` in a modern request, and `-32002` in a legacy
  session. `Client` reports `Error::ResourceNotFound` for both.
- **Structured results that are not objects.** Only the modern era allows them. A legacy client gets
  the value as JSON text in the content of the result, and the tool list leaves out the output
  schema.
- **Invalid header annotations.** Over HTTP, a modern client leaves out each tool whose
  `x-mcp-header` annotations break the rules.

## HTTP

A modern HTTP request is one POST without a session. The body of the POST decides the era, so the
server ignores a session header on a modern request.

- **Handlers.** All modern requests of a server share one handler. Each legacy session has a handler
  of its own. Do not keep the state of a client in a handler: key it by the `RequestPrincipal` in
  `ServerCtx::extensions`.
- **Responses.** The server answers with JSON when the response is ready within one second and no
  notification comes first. Otherwise, it answers with an SSE stream. A silent stream sends
  keep-alive comments (`HttpBuilder::with_keep_alive`). A client cancels a request when it closes
  the stream.
- **Headers.** The server checks `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`, and `Mcp-Param-*`
  against the body. A difference gets `-32020`.
- **Host names.** A server that listens on a loopback address accepts only `localhost`, `127.0.0.1`,
  and `[::1]` in the `Host` header, in both eras. Any other name gets a 403, because a web page can
  point its own name at a local server. Behind a proxy that keeps the public name, list this name
  with `HttpBuilder::with_allowed_hosts`. A server on another address, or in the router of another
  application, accepts every name until you list some.
- **Notifications.** A modern client sends no notifications over HTTP. The server refuses a
  notification or a response outside a legacy session with a 400.
- **Legacy sessions.** A server without a legacy version answers GET and DELETE with a 405.

## Hosts

These hosts completed `tools/list` and `tools/call` with a server that supports only 2026-07-28. Both
send `server/discover` first, and use `initialize` with an older server. The test was on 2026-12-22,
over standard input and output.

| Host        | Version |
| ----------- | ------- |
| Claude Code | 2.1.355 |
| Codex       | 0.178.0 |

The test did not cover tasks, client input, the display of progress, or subscriptions. Other hosts,
such as the hosted connectors of claude.ai, are not tested. A server with the default versions also
serves a host that knows only the legacy era.
