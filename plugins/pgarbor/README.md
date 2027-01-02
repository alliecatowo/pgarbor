# PGArbor MCP & Agent Plugin (v0.3.0)

Install Node 22.12+ and a current PGArbor CLI on `PATH`. The plugin server (`server.mjs`) implements **MCP 2025-11-25** (negotiating across `2025-11-25`, `2025-06-18`, `2025-03-26`, and `2024-11-05`) and bridges cleanly to native `pgarbor mcp <db>` whenever the `pgarbor` binary is available, while preserving `compare_rows` and legacy tool aliases (`branches`, `tables`, `schema_diff`, `query`).

From a trusted checkout, use one disposable `.pga` file:

```sh
pgarbor init sample.pga
pgarbor exec sample.pga -c 'CREATE TABLE trees(id int PRIMARY KEY, stock int); INSERT INTO trees VALUES (1,8)'
mkdir -p "$HOME/.pgarbor"
(umask 077 && set -C && printf '%s\n' "$PWD/sample.pga" > "$HOME/.pgarbor/agent-db")
```

## Quick Setup (`pgarbor mcp --setup`)

Generate ready-to-paste MCP client configs pointing at your resolved `pgarbor` binary and `.pga` file (exits 0 without starting stdio):

```sh
pgarbor mcp sample.pga --setup claude
pgarbor mcp sample.pga --setup cursor --write
pgarbor mcp sample.pga --setup codex --write
pgarbor mcp sample.pga --setup windsurf --write
pgarbor mcp sample.pga --setup vscode --write
pgarbor mcp sample.pga --setup all
```

Supported `--setup` flags forwarded into the config: `--branch <NAME>`, `--read-only`, `--protect <BRANCH>` (repeatable), `--allow-protected-writes`, and `--audit-log <PATH>`.

## Plugin Modes

The plugin defaults to safe read-only mode (`--read-only`). Control it via environment variables:

| Variable | Effect |
| --- | --- |
| `PGARBOR_AGENT_DB` | Override `~/.pgarbor/agent-db` with an absolute `.pga` path. |
| `PGARBOR_BIN` | Override `pgarbor` binary path. |
| `PGARBOR_AGENT_MODE` | `read-only` (default) or `read-write` (enables full native MCP with hybrid protected-branch guard + auto-snapshot undo). |
| `PGARBOR_AGENT_READONLY` | Set to `1` or `true` to force read-only even if `PGARBOR_AGENT_MODE=read-write`. |
| `PGARBOR_MCP_PROTECT` | Comma-separated additional protected branch names (`--protect`). |
| `PGARBOR_MCP_AUDIT_LOG` | Optional append-only JSONL audit log path (`--audit-log`). |
| `PGARBOR_MCP_ALLOW_PROTECTED_WRITES` | Set to `1` to pass `--allow-protected-writes`. |

## Hybrid Protected-Branch Safety & Auto-Snapshot Undo

Every PGArbor `.pga` tracks `is_protected` (and `is_default`) in its branch directory (`main` is protected by default; toggle with `pgarbor branch protect|unprotect <branch>`). Add extra guards with `--protect <BRANCH>`.

- **Read-only (`--read-only`)**: hard refusal (`25006`) for every mutation everywhere.
- **Protected branches** (`is_protected || is_default || --protect`): read-only tools, `pgarbor_branch_create`, `pgarbor_migration_dry_run`, and `pgarbor_branch_ephemeral_query` run freely. Direct writes/DDL/`pgarbor_branch_reset`/`pgarbor_branch_undo`/`pgarbor_branch_delete` require `confirm_protected: true` (or `--allow-protected-writes`); otherwise the server returns a structured refusal suggesting `pgarbor_branch_create`, `pgarbor_migration_dry_run`, or `confirm_protected: true`.
- **Unprotected branches (and confirmed protected writes)**: PGArbor automatically creates a pre-mutation safety snapshot (`mcp-before-<seq>`) before mutating `pgarbor_query`, mutating `EXPLAIN (ANALYZE)`, or `pgarbor_branch_reset` and returns `"undo_snapshot": "<label>"` for 1-call rollback via `pgarbor_branch_undo`.
- **Audit logging (`--audit-log <PATH>`)**: appends JSONL metadata (`timestamp_ms`, `tool`, `branch`, `is_protected`, `undo_snapshot`, `duration_ms`, `is_error`) without ever logging SQL text, passwords, or secrets.

## Tools (13 Native + `compare_rows`)

All tools advertise MCP 2025-11-25 `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`).

| Tool | Read-Only | Purpose |
| --- | :---: | --- |
| `pgarbor_query` | No* | Execute SQL on a branch (`confirm_protected`, returns `undo_snapshot` on writes). |
| `pgarbor_schema` | Yes | Inspect tables, views, indexes, and column types. |
| `pgarbor_explain` | Yes* | Return `EXPLAIN` (or `EXPLAIN (ANALYZE)`) plan. |
| `pgarbor_branch_list` | Yes | List active (or retained deleted) branches. |
| `pgarbor_branch_create` | No | Create an instant zero-copy copy-on-write branch. |
| `pgarbor_branch_diff` | Yes | Diff schema changes between two branches (`from`, `to`). |
| `pgarbor_branch_reset` | No | Reset a branch head to another branch (`confirm_protected`, returns `undo_snapshot`). |
| `pgarbor_vector_search` | Yes | Read-only pgvector similarity search with HNSW iterative scan and hybrid BM25 + RRF reranking. |
| `pgarbor_branch_ephemeral_query` | No | Run SQL/DDL on an isolated scratch branch, return results + diff, and always delete it. |
| `pgarbor_migration_dry_run` | No | Dry-run migration SQL on a scratch branch, report added/modified/removed tables, and unconditionally purge it. |
| `pgarbor_branch_undo` | No | Rewind a branch to a snapshot/LSN/timestamp/branch or prior history point while saving a backup branch. |
| `pgarbor_branch_delete` | No | Delete a non-default branch cleanly (`confirm_protected` for non-default protected branches). |
| `pgarbor_branch_status` | Yes | Rich status: head seq, parent, default/protected flags, expiry, space, and fork diff summary. |
| `compare_rows` | Yes | Plugin-level exact row comparison across two branches (up to 500 rows/side, composite keys, counts by default). |

\* `pgarbor_query` is read-only safe when given pure read-only SQL; `pgarbor_explain` with `analyze: true` enforces the protected-branch guard on mutating SQL.

## Resources & Resource Templates

- `pgarbor://status` — default branch, protection policy, and branch status summary.
- `pgarbor://branches` — active branches with head seq, parent, default/protected flags, and snapshots.
- `pgarbor://schema/<default_branch>` — tables, views, indexes, and column types.
- `pgarbor://schema/{branch}` — schema for any branch.
- `pgarbor://table/{branch}/{table}` — columns, indexes, and row count for a table/view (`schema.table` supported).
- `pgarbor://diff/{branch}` — schema diff of a branch against its fork point.

## Prompts

- `safe-migration` (`migration_sql`, optional `branch`)
- `debug-slow-query` (`sql`, optional `branch`)
- `review-branch-diff` (`from`, `to`)
- `semantic-search` (`table`, `query`, optional `vector_column`, `text_column`, `branch`)

## Wire Branch Routing & Git Integration

When serving over PostgreSQL wire protocol (`pgarbor serve app.pga --branch-routing`), clients route to a branch with either:

- **`database@branch`** (split on the last `@`), e.g. `postgres://postgres@127.0.0.1:5432/postgres@feature/login`
- **`-c pgarbor.branch=NAME`**, e.g. `postgres://postgres@127.0.0.1:5432/postgres?options=-c%20pgarbor.branch=feature/login`

Map the current git branch to a PGArbor branch and routed `DATABASE_URL` hint:

```sh
pgarbor branch for-git --create --from main
pgarbor branch for-git --git-branch feat/login --prefix work/ --json
```

## If the native server disconnects

The bridge uses standard output for protocol replies and discards the native child’s diagnostic stream. A broken input pipe fails the outstanding call. Check the branch state before repeating a write, since the command may already have committed. For diagnostics, run the native CLI directly against a disposable database.

## Testing

Run `node plugins/pgarbor/test.mjs` to exercise MCP 2025-11-25 negotiation, annotations, resources, prompts, protected-branch safety, read-only enforcement, and `compare_rows`. See [license terms](LICENSE).
