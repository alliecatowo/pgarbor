# Optional Cloud MCP tools

The stdio server in `cloud/mcp` is launched separately from the local plugin. The host pins a full grant UUID at startup and provides a static `PGARBOR_MCP_TOKEN`. Tool calls cannot change the endpoint, grant, branch or save flag. All-branch and writable grants are refused.

- `pgarbor_cloud_connection` takes no arguments. Its JSON text contains the matched grant ID, target kind, branch, writable flag, revision and expiry (Unix seconds).
- `pgarbor_cloud_query` requires SQL and a positive integer revision from inspection in the same process. It accepts optional positional parameters as strings or null. The server checks the scope again and requests a disposable batch at that revision. Successful JSON text contains the target kind, branch, revision, remaining daily allowance and results. It refuses output above 32 KiB.

A successful result describes the admitted revision. Discarding SQL effects does not undo quota or activity records. Connection inspection and query submission are separate operations. The gateway enforces the revision when admitting SQL. The server exposes no persistence or credential management tools.
