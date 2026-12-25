+++
title = "Codex and Claude Code"
weight = 17
+++

Give an agent a disposable database to inspect. The [plugin](https://github.com/alliecatowo/pgarbor/tree/main/plugins/pgarbor) includes a local MCP server and two skills. The server accepts one file selected by the host. Your model provider can see query results. Use synthetic data.

## Connect a file

[Install the CLI](@/docs/quickstart.md) and Node.js 22.12 or newer. From the repository root, create a fresh fixture and save its absolute path.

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

Ask the agent to “Use PGArbor MCP to list branches and public tables, then show stock for tree 1 on main.” Expect 8. The four tools are `branches`, `tables`, `schema_diff` and `query`. Each call starts a separate process. Schema comparisons show changes since the fork. Compare selected rows by querying each branch.

Next, ask “Use the CLI skill on sample.pga to fork rehearsal from main and add one unit to tree 1 there. Verify both values and stop before apply.” This step needs separate shell permission. You should see 9 on rehearsal and 8 on main. [Review the branch rules](@/docs/branching.md) before applying changes.

## Troubleshooting

Close writers before querying. Limit output to selected keys and columns. Calls stop at 10 seconds or 256 KiB of output. Check that the host can find `pgarbor` on PATH. Hosts that forward `PGARBOR_AGENT_DB` use that value in preference to the selector. Restart the client after changing the file.
