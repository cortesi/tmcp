# Protocol eras

tmcp speaks two eras of the Model Context Protocol, on both clients and servers.

- **Legacy**: 2025-11-25 and 2025-06-18 (and 2025-03-26 in the current default set). A connection
  starts with `initialize`, and has a session.
- **Modern**: 2026-07-28. There is no handshake and no session. Each request carries its protocol
  version, client capabilities, client software, and log level in `_meta`.

A peer can support both eras at the same time. This lets one tmcp program talk to old and new peers,
and lets a relay connect a peer of one era to a peer of the other.

## Choosing the versions

`Client::with_protocol_versions` and `Server::with_protocol_versions` take a
`SupportedProtocolVersions`, in order of preference.

| Set                                            | Behavior                                    |
| ---------------------------------------------- | ------------------------------------------- |
| `SupportedProtocolVersions::default()`         | Legacy versions only, for now               |
| `SupportedProtocolVersions::legacy_only()`     | Legacy versions only                        |
| `SupportedProtocolVersions::modern_only()`     | 2026-07-28 only: no legacy layer at all     |
| A set with 2026-07-28 and a legacy version     | Dual era                                    |

A dual-era set, such as the one below, is the usual choice for a program that must reach every
peer:

```rust
use tmcp::schema::{ProtocolVersion, SupportedProtocolVersions};

let versions = SupportedProtocolVersions::new([
    ProtocolVersion::V2026_07_28,
    ProtocolVersion::V2025_11_25,
])
.unwrap();
```

## How each side finds the era

**Servers** choose the era of each request.

- A request with `io.modelcontextprotocol/protocolVersion` in its `_meta` is modern. A version that
  the server does not support gets `-32022`, which lists the supported versions.
- `initialize` starts a legacy session. Requests in the session are legacy.
- A server without modern versions acts as a server of 2025-11-25. It ignores the modern `_meta`,
  and answers `server/discover` with `-32601`, so that a probing client falls back.

**Clients** find the era in `Client::init`.

1. A client with a modern version sends `server/discover`. A modern answer ends the search, and a
   `-32022` that names a shared version starts one more probe.
2. Any other answer means a legacy server. A client with a legacy version then sends `initialize`.
   A client without one fails, and a timeout stays `Error::Timeout`.
3. The probe of a client with a fallback waits at most `with_discovery_timeout` (10 s by default),
   or the request timeout if that is shorter.

`Client::era` and `ServerCtx::era` report the result.

## The era-neutral API

These APIs work in both eras, and they stay when the legacy layer goes.

| API                                                  | Use                                             |
| ---------------------------------------------------- | ----------------------------------------------- |
| `ServerHandler::describe`, `ServerDescription`       | The server's identity and capabilities          |
| `RequestContext`, `ServerCtx::era`                   | The protocol context of a request               |
| `ServerCtx::elicit`, `create_message`, `list_roots`  | Ask the client for input                        |
| `InputRequiredResult`, `ServerCtx::input`           | Explicit client input, without a held handler   |
| `ServerHandler::custom_request`, `Client::send_request` | Custom methods from client to server         |
| `Client::listen`, `resource_subscriptions_changed`   | Change notifications                            |
| `Client::set_level`                                  | The log level of later requests                 |
| `Server::with_cache_hints`, `with_cache`             | Cache hints of modern results                   |
| `TaskStore`, `ServerCtx::accepts_tasks`              | The Tasks extension (modern requests only)      |
| `Client::server`, `McpApi`                           | What a client knows about its server            |

### Asking the client for input

In a legacy session, `ServerCtx::elicit` sends `elicitation/create` to the client, and waits for the
answer. A modern request has no server-to-client requests. There, the server holds the handler,
answers the request with an `input_required` result, and resumes the handler when the client
retries with its answers. The handler code is the same in both eras. `Client` answers input
requests with its `ClientHandler`, and retries, on its own.

A handler that must not stay in memory between rounds uses the explicit API instead. It returns an
`InputRequiredResult` with its own `requestState`, and reads the answers with `ServerCtx::input`.

## Legacy-only APIs

Each legacy-only API sits behind one door, so that its uses are easy to find and to remove.

| Legacy-only API                                         | Modern replacement                                    |
| ------------------------------------------------------- | ----------------------------------------------------- |
| `ServerCtx::legacy()` `.send_request`, `.ping`           | `ServerHandler::custom_request`, from client to server |
| `ClientHandler::custom_request`, `pong`                  | Custom methods on the server                           |
| `ServerHandler::subscribe_resource`, `unsubscribe_resource` | `resource_subscriptions_changed` and `Client::listen` |
| `Client::subscribe`, `unsubscribe`                       | `Client::listen`                                      |
| HTTP sessions, the GET stream, `Last-Event-ID`           | One POST for each request, and `Client::listen`       |
| `ToolSet` group activation tools                         | Activation by the operator, with `ToolSet::activate_group` |

The tasks of 2025-11-25 are gone. Their replacement, the Tasks extension, works in modern requests
only.

## Behavior that differs between the eras

- **Capabilities.** A modern `ServerCtx::elicit`, `create_message`, or `list_roots` fails with
  `-32021` when the client did not declare the capability on the request. The legacy path sends the
  request anyway.
- **Change notifications.** A modern client receives list changes and resource updates only through
  a subscription from `Client::listen`. A legacy session receives them on the connection.
- **Ping.** `Client::ping` sends `server/discover` to a modern server.
- **Resource not found.** The error code is `-32602` in modern requests, and `-32002` in legacy
  sessions.
- **Progressive discovery.** A modern request sees the tools that the operator activated. A legacy
  session can also activate groups itself.
- **Tool lists.** A modern client over HTTP leaves out each tool whose `x-mcp-header` annotations
  break the rules. It also mirrors annotated arguments into `Mcp-Param-*` headers.

## HTTP

A modern HTTP request is one POST without a session. The server checks its `MCP-Protocol-Version`,
`Mcp-Method`, `Mcp-Name`, and `Mcp-Param-*` headers against its body. It answers with JSON when the
response is ready at once, and else with an SSE stream that sends keep-alives
(`HttpBuilder::with_keep_alive`). Closing the stream cancels the request. One handler instance
serves every modern request of a server, while each legacy session keeps its own instance. A server
without legacy versions answers GET and DELETE with `405`.

## Removal rehearsal

`SupportedProtocolVersions::modern_only()` runs a client or a server as if the legacy layer were
gone. A run of the whole test suite with modern-only defaults found these results:

- The tests that failed exercise legacy features by design: server-to-client requests, `ping`,
  legacy wire fixtures, HTTP sessions, change notifications without a subscription, and elicitation
  by clients that declare no capability.
- The client's discovery probe ignored the request timeout, and reported a timeout as a legacy
  server. This is fixed.

## Ecosystem checks

The default version set stays legacy-only until the hosts that launch tmcp servers are known to
speak 2026-07-28:

| Host                     | 2026-07-28 | Checked |
| ------------------------ | ---------- | ------- |
| Claude hosted connectors | Unknown    | No      |
| Claude Code              | Unknown    | No      |
| Codex                    | Unknown    | No      |

A server with a dual-era set serves every one of these hosts in the meantime.
