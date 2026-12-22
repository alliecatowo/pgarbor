# pgarbor-cli: branch errors say what to do next

Status: accepted with the feat-cli lane.

## Problem

Branch-name errors from `pgarbor branch ...` carried only the engine message. An unknown
name gave no hint about the name the user probably meant, and an existing name gave no hint
about the way out.

## Change

- `cmd/branch/hints.rs` adds a `hint` to two engine errors raised inside the branch commands
  that open the database through `with_db` (create, list, rename, delete, restore, purge,
  set-default). The engine message, SQLSTATE and exit code do not change.
  - 42704 `branch "x" does not exist`: `did you mean "y"?` for the live branch whose name is
    closest to `x` (edit distance at most `max(2, len/3)`, ties by name); otherwise
    `see the branches with: pgarbor branch list`.
  - 42710 `branch "x" already exists`: `choose another name, or see the branches with: pgarbor branch list`.
- The hint goes through `CliError`, so the text output (`  hint: ...`) and `--json`
  (`"hint"` in the error object) carry the same fact.
- Errors that already have a hint pass through unchanged.
- Exit codes are unchanged: 5 for 42704, 6 for 42710 (see `exit.rs`, FROZEN).
- A database served by another process keeps the existing messages from `open.rs`
  (exit 4, the `pgarbor serve` pid and branch, and the `branch exec` hint).

## Extension (w3b-012)

- Every `pgarbor branch` command adds the hints, including reset, compare, diff, apply,
  release-fork, detach, export, link and exec (local and through a serving process).
- Also hinted: a deleted branch of the asked name (restore command), `restore` suggestions from
  deleted names, unknown and taken snapshot labels, and a branch other sessions are using.
- Commands the serving process does not run for the client (reset, compare, diff, apply, ...) now
  say to stop the process holding the file, not to use `branch exec`.
- The control socket's `listen` failure reply carries `hint`, `detail` and `sqlstate` when present,
  so `branch exec` against a served file reports the same facts, `--json` included.

## Tests

- `crates/pgarbor-cli/tests/branch_error_hints.rs`: suggestion in text and JSON, the fallback
  hint, the exists hint with exit 6, and that a failed rename leaves the branch list unchanged.
- `hints.rs` unit tests: message parsing and the closest-name rule.
