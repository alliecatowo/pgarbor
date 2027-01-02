+++
title = "Codex and Claude Code"
weight = 17
+++

Give an agent a disposable database to inspect. The [plugin](https://github.com/alliecatowo/pgarbor/tree/main/plugins/pgarbor) includes a local MCP server and two skills. The server accepts one file selected by the host. Your model provider can see query results. Use synthetic data.

## Inspect a Cloud branch

The optional Cloud MCP server runs separately from the local file plugin. Use a trusted checkout and synthetic data. An assistant can read data from the authorized database and send results to its model provider. A branch selector does not redact sensitive rows.

1. In **Projects → Connect an app**, create a static token for one branch with changes discarded. Set a [daily connection limit](/docs/platform/#set-a-daily-connection-limit) to bound the requests an agent can spend. You can also use a private preview connection. Save the token in your secret manager. Under **Verify connection**, copy the full grant ID. A writable token or an all-branch token will be rejected.
2. In the repository root, use mise to install the locked dependencies and run the offline tests. Then print the configuration for your host. Replace `GRANT_ID` with the ID, never the token.

```sh
mise run cloud-mcp
mise run cloud-mcp -- codex GRANT_ID
mise run cloud-mcp -- claude GRANT_ID
```

3. Merge the Codex output into [config.toml](https://developers.openai.com/codex/mcp/) or the Claude Code entry into a trusted [MCP configuration](https://code.claude.com/docs/en/mcp). Review the absolute paths. Regenerate after moving the checkout or changing Node versions. Keep machine-specific files out of version control.
4. Supply `PGARBOR_MCP_TOKEN` through the host’s secret environment and restart the host. Keep shell and file tools away from that environment. Never paste the token into a prompt, config file or command argument. The server ignores `PGARBOR_SQL_TOKEN` and connects only to PGArbor Cloud.
5. Ask the agent to call `pgarbor_cloud_connection`. Compare the grant ID, project or preview target, branch and revision with the console. Then ask for `pgarbor_cloud_query` with the returned revision. This example assumes revision 7.

```json
{
  "revision": 7,
  "sql": "SELECT table_name FROM information_schema.tables WHERE table_schema = $1::text ORDER BY table_name LIMIT 10",
  "params": ["public"]
}
```

The server checks the grant again before each batch. If the revision moves, inspect again before retrying. Queries run against a disposable copy. SQL can modify that copy within the batch, but the server never requests a save. Each admitted batch consumes one request, even if its response exceeds the MCP limit of 32 KiB. Select fewer rows or columns if needed.

Revoke the token in Projects when finished. Revocation blocks new queries. Results already shared with an assistant can remain in its history. Remove the host configuration and secret when you disconnect.

## Connect a file

For an installable VS Code extension and local agent marketplace, follow the [editor and agent tools guide](https://github.com/alliecatowo/pgarbor/blob/main/packaging/editor-install.md). Use the matching CLI for migration checks and MCP setup. You can also build from a checkout with `mise run build`, then run `mise run editor-package tools` to generate the VSIX and ZIP.

[Install the CLI](/docs/quickstart/) and Node.js 22.12 or newer. From the repository root, create a fresh fixture and save its absolute path.

```sh
pgarbor init sample.pga
pgarbor exec sample.pga -c "CREATE TABLE trees(id int PRIMARY KEY, stock int); INSERT INTO trees VALUES(1, 8)"
mkdir -p "$HOME/.pgarbor"
(umask 077 && set -C && printf '%s\n' "$PWD/sample.pga" > "$HOME/.pgarbor/agent-db")
```

The selector is shared by local plugin sessions for your user. If it already exists, review it before changing it. Start your chosen client from this shell. For Codex run

```sh
codex plugin marketplace add "$PWD"
codex plugin add pgarbor@pgarbor-tools
codex
```

For Claude Code run

```sh
claude plugin marketplace add "$PWD"
claude plugin install pgarbor@pgarbor-tools
claude
```

## Verify a branch

Ask the agent to “Use PGArbor MCP to list branches and public tables, then show stock for tree 1 on main.” Expect 8. The agent can inspect the fixture with `branches`, `tables` and `query`.

Next, ask “Use the CLI skill on sample.pga to fork stock-preview from main and add one unit to tree 1 there. Verify both values and stop before apply.” This step needs separate shell permission. [Review the branch rules](/docs/branching/) before applying changes.

## Compare two branches

Ask “Use PGArbor MCP to compare stock by id on main and stock-preview. Give me counts first.” The agent can call `compare_rows` with these arguments.

```json
{
  "base": "main",
  "branch": "stock-preview",
  "table": "trees",
  "keys": ["id"],
  "columns": ["stock"]
}
```

Both branches have one row. The result shows **one changed**, zero added and zero removed. Counts come with branch IDs and sequences. To see the synthetic values, request `"examples": 1`. The changed sample shows key `["1"]`, before `["8"]` and after `["9"]`. The tool compares text to preserve large integers and keeps SQL null separate. Editing a key produces a removal and an addition.

Pick up to four key columns that together uniquely identify each row and never contain null. Choose up to sixteen other columns. The comparison covers those columns in one public table, up to 500 rows on each side. Larger tables need narrower `query` samples. A sample cannot prove the whole table matches.

Use `schema_diff` with `branch` alone for changes since the fork. Include `base` to compare against its current head. A stock update changes data and leaves the schema unchanged.

## Troubleshooting

Close writers before querying. Limit output to selected keys and columns. Each call has a ten-second CLI budget and a 256 KiB output limit. Row comparison uses separate reads and checks for moved branch heads. Stop writers before retrying. Check that the host can find `pgarbor` on PATH. Hosts that forward `PGARBOR_AGENT_DB` use that value in preference to the selector. Restart the client after changing the file.
