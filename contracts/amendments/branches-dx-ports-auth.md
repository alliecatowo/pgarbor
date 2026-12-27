# Amendment: branches-dx-ports-auth (next-generation §3, B1-B5)

Status: implemented (unit 4B-branch-dx-ports-auth). Amends `pgarbor-branches.md`,
`pgarbor-wire.md`, and `pgarbor-cli.md`.

## Summary

Implements the B1-B5 branch developer-experience primitives within the existing
`M` directory metadata namespace (no superblock format version bump, no
`BranchRecord` binary layout change, forward-compatible with older readers per
`pgarbor-branches.md` §Directory format):

1. **Per-branch listener port allocator (B1).**
   - `pgarbor_wire::listener::BranchPortAllocator` manages an inclusive TCP range
     (e.g. `5433-5532`), preserves recorded `branch_id -> port` assignments, fails
     explicitly (`address in use`) if a recorded port is occupied, and returns
     `53400` when the range is exhausted.
   - `BranchManager::{branch_port, all_branch_ports, assign_branch_port, release_branch_port}`
     persists the mapping under directory metadata key `Mbranch_ports` and mirrors
     it in `Mdx:<branch_id>.port`.
   - `pgarbor serve` accepts `-c pgarbor.branch_ports=START-END` (main/default
     branch stays on `--port`; non-default branches receive a stable port from
     the range).
   - `pgarbor_cli::cmd::branch::url` (`branch url NAME`) resolves the live
     discovery listener first, then the recorded port, and never falls back to a
     different branch's port.

2. **Branch authentication policy (B2).**
   - Per-branch metadata `Mdx:<branch_id>` records `from_past`, `open_to_roles`,
     and `inherited_role_oids`.
   - `BranchManager::authorize_branch_role` enforces:
     - Past-time branches (`from_past && !open_to_roles`) admit only superusers
       of the default branch (`42501` otherwise).
     - Roles inherited from the fork (`inherited_role_oids`) return
       `BranchRoleSource::DefaultBranch` so password rotation, `LOGIN`, and
       `DROP ROLE` on the default branch apply immediately to child branches.
     - Branch-local roles return `BranchRoleSource::BranchLocal`.
   - Deliberate difference from a separate cluster, scoped to branch listeners.

3. **Protection, history, `--at`, and undo-preserving reset (B3).**
   - Default branch is protected by default (`Mdx:<id>.protected = None` resolves
     to `true` for the default branch and `false` for others).
     `BranchManager::set_protected` / `cmd::branch::dx::set_protected` toggle it.
   - `delete_checked`, `reset_with_undo`, `reset_at`, `cmd::branch::basic::delete_on`,
     and `cmd::branch::reset_compare::reset` refuse protected branches with an
     actionable hint to unprotect first.
   - `AtTarget::parse` accepts PostgreSQL LSNs (`X/Y`) and timestamps with an
     explicit timezone offset (`Z`, `±HH`, `±HHMM`, `±HH:MM`). Bare timestamps
     without an offset are rejected with `22023`.
   - `BranchManager::{history_points, resolve_at, create_at, reset_at}` resolves
     strictly to the last recorded point at or before the target and errors
     naming the oldest recorded time/LSN when outside the window (no nearest
     match). Optional explicit points live under `Mhist:<branch_id>`.
   - `reset_with_undo` and `reset_at` atomically preserve the old head (including
     `extra_databases`) as a named active undo branch in the same directory commit.
   - `cmd::history` implements `pgarbor history <branch>`.

4. **Multi-database compare, diff roots, and export (B4).**
   - `compare::compare` and `compare::compare_since_fork` lift the single-database
     (`BR-06`) refusal and compare `postgres` (oid 5) plus every OID in
     `extra_databases` (and fork `databases`). New `extra_databases` fields on
     `CompareReport` and `SinceForkReport` are omitted in JSON when empty.
   - Page accounting traces all database roots of each branch when
     `extra_databases` is non-empty.
   - `export::export_branch` lifts the single-database (`BR-10`) refusal, copies
     all `extra_databases` roots, and verifies them before publication.
   - `BranchManager::diff_roots_all` resolves `DiffRoots` for every database OID
     from one snapshot.

5. **Expiry, sweep, and `pgarbor run` (B5).**
   - `EPHEMERAL_EXPIRY_MS = 24h`, `RUN_EXPIRY_MS = 7d`,
     `DEFAULT_HISTORY_WINDOW_MS = 24h`, plus `parse_duration_ms`.
   - `BranchManager::sweep_expired` / `sweep_expired_with_window` skips the
     default branch, protected branches, branches with active sessions, and
     branches with active children. Expired active branches are soft-deleted
     (retaining roots) with `purge_after_unix_ms = now + history_window_ms`;
     tombstones past `purge_after_unix_ms` are purged and their recorded ports
     released.
   - `pgarbor serve` sweeps on writable open and every 60 seconds in a
     background thread that stops cleanly on shutdown.
   - `cmd::run` implements `pgarbor run [--branch N | --ephemeral] [--from B] [--expires D] -- <cmd>`,
     setting `DATABASE_URL`, `PGARBOR_BRANCH`, and `PGARBOR_URL`.
   - `pgarbor_wire::registry::ConnRegistry` tracks per-connection `(branch, branch_id, connected_unix_ms)`
     with `sessions()`, `sessions_on_branch()`, `has_sessions_on_branch()`, and
     `terminate_branch()`.

6. **Copy-only default for `detach`/`export` and `--no-statistics`.**
   - `DetachStrategy` default changes from `Auto` to `Copy` so `detach` and
     `export` copy only reachable current pages by default and never reflink
     history or other branches' pages.
   - `DetachOptions::include_statistics` defaults to `true`. When `false`
     (`--no-statistics`), `export` rebuilds trees excluding
     `pgarbor_common::stats_keys::is_stats_key` entries, and `detach` refuses
     reflink (`ReflinkRequired`) or falls back to copy (`Auto`).

## Remaining wiring in shared files

These files were outside this unit's allowed edit list and should be wired during
integration:

- `crates/pgarbor-cli/src/cli.rs` & `dispatch.rs`: clap definitions for
  `--branch-ports`, `branch url`, `branch protect`/`unprotect`,
  `branch create --at/--open-to-roles`, `branch reset --at/--confirm/--undo-branch`,
  `branch export --no-statistics`, `branch detach` default `StrategyArg::Copy`,
  `history <branch>`, and `run`.
- `crates/pgarbor-cli/src/control.rs`: integrate `BranchPortAllocator` into
  on-demand listener binding and persist assigned ports via `BranchManager`.
- `crates/pgarbor-wire/src/auth.rs` & `connection.rs`: call
  `authorize_branch_role` and `ConnRegistry::set_session_branch`.
- `crates/pgarbor/src/branches.rs` & `apply.rs`: wire multi-database `diff_branch`
  (via `BranchManager::diff_roots_all`) and multi-database `apply_branch`.
- `crates/pgarbor/tests/it/main.rs`: add `mod wave4_branch_dx;`.
- `crates/pgarbor-branches/tests/br-11.rs`: pass `strategy: DetachStrategy::Auto`
  in tests that specifically verify `Auto` fallback behavior.
