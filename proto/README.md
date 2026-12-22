Copies of the official MCP schema from the [Model Context Protocol
specification](https://github.com/modelcontextprotocol/modelcontextprotocol)
repository, for reference and as test fixtures.

| File                     | Source                                                    |
| ------------------------ | --------------------------------------------------------- |
| `schema-25-03-26.ts`     | `schema/2025-03-26/schema.ts`                             |
| `schema-25-06-18.ts`     | `schema/2025-06-18/schema.ts`                             |
| `schema-25-11-25.ts`     | `schema/2025-11-25/schema.ts`                             |
| `schema-26-07-28.ts`     | `schema/2026-07-28/schema.ts`                             |
| `schema-26-07-28.json`   | `schema/2026-07-28/schema.json`, generated from the `.ts` |
| `examples-26-07-28/`     | `schema/2026-07-28/examples/`, one JSON file per example  |
| `ext-tasks-26-07-28.ts`  | `schema/2026-07-28/schema.ts` of the Tasks extension      |

The specification files come from commit
`2bbace557bbf2cb5d03d6f9b48905415cd7607b0` of
`modelcontextprotocol/modelcontextprotocol` (2026-11-24). That commit holds the
2026-07-28 release and its later documentation errata. The upstream `draft`
schema differs from 2026-07-28 only in one fix: an optional `_meta` field on
`CreateMessageRequestParams`, `ElicitRequestFormParams`,
`ElicitRequestURLParams`, `ElicitResult`, and `ListRootsResult`.

The Tasks extension file comes from commit
`cc9aaac1047a9440b07486e38f37060bbebeef4c` of
[`modelcontextprotocol/ext-tasks`](https://github.com/modelcontextprotocol/ext-tasks).
It imports its base types from the 2026-07-28 core schema.

To refresh a file, fetch it at a newer commit, for example:

```sh
gh api "repos/modelcontextprotocol/modelcontextprotocol/contents/schema/2026-07-28/schema.ts?ref=<sha>" \
  -H "Accept: application/vnd.github.raw" > schema-26-07-28.ts
```

Do not edit these files by hand.
