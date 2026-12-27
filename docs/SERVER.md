# RUSQL server

`rusql-server` exposes the agent Session protocol over TCP and an optional
HTTP bridge for the bundled browser UI in `gui/index.html`.

```sh
cargo run --bin rusql-server -- app.db --listen 127.0.0.1:7878 --http --allow-write
# open http://127.0.0.1:7878/ in a browser
```

TCP mode speaks one JSON request per line (same envelopes as `rusql --agent`).
Set `--token TOKEN` or `RUSQL_SERVER_TOKEN` to require `AUTH TOKEN` first.
HTTP mode serves `POST /call` with the same JSON requests and `GET /schema`.
The same binary also exposes the local MCP HTTP transport when embedded through
`Session::serve_mcp_http(listener)`: POST JSON-RPC to `/mcp`, with resources,
prompts, progress notifications and the stdio tool set.

The trust boundary is the host: bind to localhost or run behind TLS. Token
authentication is a shared secret, not per-user authorization; use agent
`Policy` table/write grants, row filters, column masking/hiding, write quotas,
commit rate limits, session deadlines and preview/approval for stricter control.
