
We use [snips](https://github.com/cortesi/snips) to manage snippets in
README.md. To update run:

```sh
snips
```

## Conformance

The examples `conformance_server` and `conformance_client` are the programs that
the [MCP conformance suite](https://github.com/modelcontextprotocol/conformance)
tests. It needs Node.js. To run its server scenarios against the server, and its
client scenarios against the client:

```sh
cargo run --example conformance_server -- --port 3000 &
npx @modelcontextprotocol/conformance@0.2.0 server \
  --url http://127.0.0.1:3000/ --requirements 2026-07-28

cargo build --example conformance_client
npx @modelcontextprotocol/conformance@0.2.0 client \
  --command target/debug/examples/conformance_client --requirements 2026-07-28
```

Run both again with `--requirements 2025-11-25`, for the legacy protocol.
