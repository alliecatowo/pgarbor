# PGArbor for Codex and Claude Code

Install Node 22.12+ and a current PGArbor CLI on PATH. From a trusted checkout use one disposable file. Only the host chooses the file. Queries run as the local CLI role and results are visible to your model provider. Keep sensitive data out of the fixture.

```sh
pgarbor init sample.pga
pgarbor exec sample.pga -c 'CREATE TABLE trees(id int PRIMARY KEY, stock int); INSERT INTO trees VALUES (1,8)'
mkdir -p "$HOME/.pgarbor"
(umask 077 && set -C && printf '%s\n' "$PWD/sample.pga" > "$HOME/.pgarbor/agent-db")
```

Choose a host and launch it from this shell. The file selector is shared by local plugin sessions for your user. If it already exists, review it before changing it. Restart after changes. Hosts forwarding PGARBOR_AGENT_DB override the selector. Keep the CLI on PATH for Codex.

```sh
codex plugin marketplace add "$PWD"
codex plugin add pgarbor@pgarbor-tools
codex
```

```sh
claude plugin marketplace add .
claude plugin install pgarbor@pgarbor-tools
claude
```

For other stdio clients run `node /absolute/path/to/plugins/pgarbor/server.mjs` with the same environment. Set PGARBOR_BIN to an absolute CLI path if needed.

Try “List my branches and show stock for tree 1 on main.” Only read-only SQL is exposed. Calls are independent and limited to 10 seconds and 256 KiB of output. Close writers first. Branch names must start with an ASCII letter, digit or underscore and use letters, digits, underscores, dots, slashes or hyphens (128 characters maximum).

## Review a change

Ask “Use the CLI skill to create stock-preview from main and add one unit to tree 1. Verify main and stop before apply.” This requires separate shell access with write permissions. Then ask “Compare stock by id on main and stock-preview using MCP. Give me counts first.”

| Tool | Scope |
| --- | --- |
| `branches`, `tables` | List branches or public tables on one branch. |
| `schema_diff` | Compare a branch with its fork point. Supply `base` for another branch’s current head. |
| `query` | Execute bounded read-only SQL. |
| `compare_rows` | Compare selected columns in one public table on two branches. |

```json
{"base":"main","branch":"stock-preview","table":"trees","keys":["id"],"columns":["stock"]}
```

Expect one changed row with the sample above. Only counts and comparison metadata return by default. Add `"examples":1` for one example per kind. Key and value arrays follow the specified column order. A key edit appears as a removal and addition. SQL null remains null. Other values use engine text, including large integers. Differences in text formatting count as changes.

Use 1–4 unique non-null key columns and 1–16 other columns. Names must start with an ASCII letter or underscore and contain only letters, underscores and digits, up to 63 characters. The tool checks branch IDs and sequences before and after reading up to 500 rows per side. Each CLI response and the comparison output must fit 256 KiB. It rejects oversized tables, duplicate or null keys, different selected type IDs and changed heads. These are separate reads. Keep writers closed and use stable data. Matching projections say nothing about other columns or tables.

Run `node plugins/pgarbor/test.mjs` to exercise the stdio protocol against a temporary database. See [license terms](LICENSE).
