# Branch listing from SQL

New PGArbor functions, callable by every role from any client:

- `pgarbor_current_branch() -> text`: the session's branch (follows a rename).
- `pgarbor_branches() -> setof (name text, parent text, created timestamptz, fork_point bigint,
  size_bytes bigint, is_default boolean)`: active branches in name order. `parent` and
  `fork_point` are NULL for a branch that was not forked. `fork_point` is the commit sequence at
  which the branch was created. `size_bytes` counts every page reachable from the branch, shared
  pages included; computing it walks the branch trees, so a call costs O(database pages).

Both read the branch directory as it is now, not as of the transaction snapshot.

Contract changes:

- `pgarbor_types::catalog_data` gains hand-written `PGARBOR_PROCS` (OIDs 9900..9999), found by
  `builtin_proc` and `procs_named` but not part of `PROCS`, so `pg_proc` is unchanged.
- `catalog::SessionInfo` and `exec::EngineServices` gain `current_branch()` and `branches()`,
  and `catalog::session::BranchRow` is new.
