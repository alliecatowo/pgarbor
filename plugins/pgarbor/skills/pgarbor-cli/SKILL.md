---
name: pgarbor-cli
description: Manage PGArbor branches, git-branch mapping, wire branch routing, MCP setup, and safe SQL previews with the CLI.
---

Use a trusted development file the user names. Confirm the file, parent, and proposed branch. Never overwrite an existing database path. Check `pgarbor version` and `pgarbor --json branch list --db "$db"` first.

## Safe Branch Preview Workflow

```sh
pgarbor exec "$db" --read-only -b main -c 'SELECT id, stock FROM trees WHERE id = 1'
pgarbor branch create stock-preview --from main --db "$db"
pgarbor exec "$db" -b stock-preview --command-stdin <<'SQL'
UPDATE trees SET stock = stock + 1 WHERE id = 1;
SQL
pgarbor exec "$db" --read-only -b stock-preview -c 'SELECT id, stock FROM trees WHERE id = 1'
pgarbor exec "$db" --read-only -b main -c 'SELECT id, stock FROM trees WHERE id = 1'
pgarbor branch diff stock-preview --db "$db"
pgarbor branch apply stock-preview --dry-run --db "$db"
```

## Protection, Git Branches & Wire Routing

- Protect/unprotect branches in the `.pga` directory (`main` is protected by default):
  ```sh
  pgarbor branch protect release --db "$db"
  pgarbor branch unprotect release --db "$db"
  ```
- Map the current git branch to a sanitized PGArbor branch and routed `DATABASE_URL` hint:
  ```sh
  pgarbor branch for-git --create --from main --db "$db"
  pgarbor branch for-git --git-branch feat/login --prefix work/ --json --db "$db"
  ```
- Serve with wire branch routing (`--branch-routing`): clients select branches using either:
  - `database@branch` (split on the last `@`), e.g. `postgres://postgres@127.0.0.1:5432/postgres@feature/login`
  - `-c pgarbor.branch=NAME`, e.g. `postgres://postgres@127.0.0.1:5432/postgres?options=-c%20pgarbor.branch=feature/login`

## MCP Setup

Generate or write client config pointing at the resolved `pgarbor` binary and `.pga` file:

```sh
pgarbor mcp "$db" --setup claude
pgarbor mcp "$db" --setup cursor --write
pgarbor mcp "$db" --setup codex --protect staging --audit-log mcp.jsonl --write
pgarbor mcp "$db" --setup windsurf --write
pgarbor mcp "$db" --setup vscode --write
pgarbor mcp "$db" --setup all
```

Report the exact branch, query result, parent check, and conflicts. Schema diff excludes row changes. Stop on errors, including unsupported SQLSTATE `0A000`. Require explicit approval before `apply`, `reset`, `delete`, or `purge` on shared or protected branches.
