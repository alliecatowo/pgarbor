+++
title = "Codex and Claude Code"
weight = 17
+++

Give an agent a disposable database to inspect. The [plugin](https://github.com/alliecatowo/pgarbor/tree/main/plugins/pgarbor) includes a local MCP server and two skills. The server accepts one file selected by the host. Your model provider can see query results. Use synthetic data.

## Connect a file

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
claude plugin marketplace add .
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
