# Multi-Agent Developer Experience (DX) Roadmap

- **Baseline revision:** `dd27bf71c` (Wave 29, PR `#434`)
- **Status:** Architecture & post-parity plan (only items marked **Shipped** exist today; Wave 30+ capabilities are proposed design targets).

## 1. Why PGArbor Fits Multi-Agent Local Development

Parallel AI coding agents (Claude Code, Cursor, Codex, CI runners) break traditional local PostgreSQL workflows: one shared `localhost:5432` instance causes schema-migration collisions, dirty test rows, and serialized test suites, while spinning up N Docker Postgres containers costs gigabytes of RAM and seconds per startup.

PGArbor's measured Wave 29 primitives already eliminate the structural bottlenecks:

| Primitive | Verified Wave 29 Measurement | Status |
| --- | --- | --- |
| Single-file CoW database (`.pga`) | 1 file, zero daemon setup, zero Docker | **Shipped** |
| Branch creation (`branch_create`) | **0.1699 ms** | **Shipped** |
| Cold `init_and_ready` | **40.966 ms** | **Shipped** |
| Idle RSS per server | **11.7 MiB** (`11,952 KB`) | **Shipped** |
| Crash durability (`kill -9` torture) | **5/5 rounds PASS**, 1,136 txns verified, 0 lost, 0 ghosts, `doctor` rc=0 | **Shipped** |
| Branch CLI (`crates/pgarbor-cli/src/cmd/branch/`) | **23 subcommands** (`create`, `list`, `link`, `resolve`, `exec`, `serve`, `rename`, `delete`, `reset`, `compare`, `diff`, `apply`, `release-fork`, `detach`, `export`, `snapshot`, `restore`, `purge`, `set-default`, `protect`, `unprotect`, `sweep`, `url`) | **Shipped** |
| `.pgabranch` handle files | Automatic discovery by `pgarbor` CLI | **Shipped** |
| Built-in stdio MCP server (`pgarbor mcp`) | **9 tools** (`query`, `schema`, `explain`, `branch_list`, `branch_create`, `branch_diff`, `branch_reset`, `vector_search`, `branch_ephemeral_query`) | **Shipped** |
| Local web console (`pgarbor dashboard`) | Start/manage local UI | **Shipped** |
| PG 18.7 compat + extensions | **234/235** regress, **130/130** isolation, **52** bundled extensions | **Shipped** |

## 2. Target Architecture (6 Pillars)

```text
  Agent A (worktree-a)      Agent B (worktree-b)      Test Runner (8 workers)
   DATABASE_URL?...         MCP stdio (branch=b)       CREATE/DROP branch/test
          \                         |                          /
           v                        v                         v
     +---------------------------------------------------------------+
     |         Single `pgarbor serve` Multiplexer (1 port)           |
     |  Startup routing: ?options=-c pgarbor.branch=X | db suffix    |
     |  Shared TLS / HBA / CRL snapshot + per-branch locks/NOTIFY    |
     +---------------------------------------------------------------+
                                    |
                                    v
     +---------------------------------------------------------------+
     |      Single `dev.pga` (Dual-Slot CoW Superblock Container)    |
     |  main -> agent/worktree-a -> test/worker-1..8 (0.17 ms forks) |
     +---------------------------------------------------------------+
```

### Pillar 1: Zero-Restart Wire Branch Routing
**Problem today:** Binding a branch over TCP generally uses a dedicated port (`serve -b NAME`) or spawns a separate listener process per branch lease.
**Proposed design:**
- Route a wire connection to a branch inside the existing `StartupMessage` handler (`crates/pgarbor-wire/src/startup_packet.rs`) using explicit, backwards-compatible selectors:
  1. `options=-c pgarbor.branch=<name>` (works with every libpq, `psycopg`, `node-pg`, `sqlx`, Prisma, Drizzle client unchanged);
  2. Optional database-name syntax (`<db>__branch__<name>` or opt-in flag `--branch-db-separator`);
  3. Default fallback to the listener's bound branch (100% backwards-compatible).
- **Security invariants:**
  - TLS, HBA, and CRL policy are evaluated **before** branch routing using the listener's immutable snapshot.
  - Database-level authorization checks apply to the target branch's database OID.
  - `LISTEN`/`NOTIFY`, advisory locks, sequences, and temp tables stay strictly scoped per branch.
  - Branch names are validated against the exact existing identifier rules (no path traversal, no implicit branch creation unless explicitly enabled).

### Pillar 2: Git-Worktree ↔ Branch Automatic Sync
**Problem today:** Multi-agent orchestrators create git worktrees (`git worktree add`), leaving agents to manually create `.pgabranch` handles and clean up orphaned DB branches.
**Proposed design:**
- Extend `pgarbor branch link` with an opt-in `--from-worktree` mode that:
  - Reads `git rev-parse --show-toplevel` and current branch name;
  - Creates/reuses a matching CoW branch forked from the base branch (e.g., `main`);
  - Writes a git-ignored `.pgabranch` file at the worktree root (pointing at the shared `.pga` path + branch name);
  - Prints/exports `DATABASE_URL` with the wire branch route.
- Lifecycle hook / command (`pgarbor branch sync --prune`):
  - Scans `git worktree list --porcelain` and deletes/marks-expired DB branches whose worktrees no longer exist (respecting `protect` flags and retention window).
  - Never deletes `main`, protected branches, or branches with active wire sessions.

### Pillar 3: MCP Migration Dry-Run, Undo & Agent Safety
**Current state:** `pgarbor mcp` ships **9 tools** (verified in Wave 29).
**Proposed expansion (planned, not yet shipped):**
1. **Migration dry-run tool:** clones the target branch to an ephemeral scratch branch (`0.17 ms`), applies the candidate SQL migration, runs schema `diff`, reports table rewrites / destructive ops (`DROP`, `ALTER TYPE`, `SET NOT NULL` scans) + row counts affected, and always deletes the scratch branch.
2. **Snapshot-backed undo tool:** wraps mutating agent operations with an automatic named snapshot (`mcp-before-<seq>`) so an agent (or human reviewer) can revert cleanly in one call.
3. **Ephemeral test-branch lease:** creates a TTL-bounded branch for an integration test suite and returns its scoped `DATABASE_URL`, with automatic GC via `branch sweep`.
4. **Structured error remediation:** enriches SQLSTATE errors in MCP JSON output with `hint`, offending object, and current branch context so agents self-correct in one turn instead of blind retries.
5. **Audit trail:** optional append-only JSONL log of every MCP tool invocation, SQL statement, branch touched, duration, and snapshot ID (never logging secrets or password literals).

### Pillar 4: Sub-Second Test Fixture Forking
**Problem today:** Running pytest/vitest/cargo tests in parallel against Postgres requires either truncating shared tables (racy), wrapping tests in a single transaction (breaks nested transactions, DDL, `LISTEN`/`NOTIFY`, 2PC), or cloning template databases (`~100–500 ms` + full copy).
**Proposed design:**
- Leverage `0.17 ms` CoW branch creation as the native test fixture primitive:
  - Seed schema + baseline fixtures once onto a read-only template branch (`test-base`, marked `protect`).
  - Each test worker (or test case) forks `test/<run>/<worker>` in `<0.5 ms`, runs arbitrary DDL, transactions, savepoints, `VACUUM`, and 2PC, and drops/purges the branch on teardown.
- Provide tiny, zero-dependency framework adapters (planned post-parity):
  - **pytest fixture plugin** (`pgarbor_branch_dsn`);
  - **vitest / jest helper**;
  - **Rust `cargo nextest` helper** using embedded `Database` or wire branch routing.

### Pillar 5: Multi-Agent Branch Dashboard
Build on the existing `pgarbor dashboard` web console with agent-focused observability:
- **Branch DAG view:** live tree of `main`, worktree branches, and ephemeral test branches with fork points, age/TTL, protection badges, and `space` delta per branch (from `branch list --tree --space`).
- **Active sessions & attribution:** join `pg_stat_activity` + `application_name` + branch name to show which agent/worktree is running which query on which branch.
- **Schema & row diff inspector:** one-click preview of `branch diff` / `branch compare` before approving `branch apply`.
- **Safe operator actions:** protect/unprotect, reset to snapshot, sweep expired branches, and read-only SQL/EXPLAIN scratchpad.

### Pillar 6: Conflict-Aware Branch Apply & Review
- Build on existing `pgarbor branch apply` and `branch diff` to emit machine-readable merge-conflict reports (row PK + column-level conflict, schema drift since fork point) so a coordinator agent can decide whether to auto-apply, rebase (`reset --to-parent` + replay migration), or escalate to a human.

## 3. Post-Parity Milestone Sequence

| Milestone | Scope | Exit Gate |
| --- | --- | --- |
| **M1: Wire Branch Routing** | Startup `options` (`pgarbor.branch`) routing on single `serve` listener + isolation tests | Unmodified `psycopg`, `node-pg`, `sqlx` hit distinct branches on 1 port; zero cross-branch `NOTIFY`/lock/row leakage under concurrent torture |
| **M2: Worktree Sync & Test Harness** | `--from-worktree`, `branch sync --prune`, pytest/vitest fixture prototypes | 8 parallel agents/workers run migrations & tests on 1 `.pga` file with `<1 ms` fork overhead and clean prune on worktree removal |
| **M3: Agent-Safe MCP v2** | Migration dry-run, auto-snapshot undo, TTL test-branch lease, JSONL audit log | Full end-to-end agent workflow demo (dry-run → inspect diff → apply → undo) passing `--read-only` denial tests |
| **M4: Multi-Agent Dashboard** | Live DAG, space delta, session attribution, conflict viewer | Browser console renders 20+ concurrent branches smoothly with one-click reset/sweep and zero unauthenticated non-loopback exposure |

## 4. Non-Goals & Guardrails

- **Not a distributed consensus database:** multi-agent local DX optimizes for single-machine, single-file `.pga` workflows (hosted preview branches are tracked separately in `docs/HOSTED.md`).
- **No silent auto-merge:** `branch apply` must fail loudly on conflicts rather than guessing.
- **Security by default:** wire listener stays loopback-only unless explicitly overridden with auth; `--read-only` MCP sessions cannot create, mutate, or run ephemeral DDL branches; no secret values appear in MCP audit logs or dashboard views.
- **PostgreSQL 18.7 parity first:** none of these DX features may weaken corpus, regression, or isolation suite parity or introduce async runtimes into engine crates.
