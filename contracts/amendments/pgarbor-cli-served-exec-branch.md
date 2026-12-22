# pgarbor-cli: branch selection for `branch exec` on a served database

Precedence is the same whether the command owns the file or the serving process does:
`--branch`/positional, then handle identity, then `$PGARBOR_BRANCH`, then the default branch.
`$PGARBOR_BRANCH` never overrides a handle, in any command.

- The control `listen` request takes an optional `branch` and `branch_id`; with neither, the server
  picks the default branch. The reply adds `branch`, the branch's current name, which
  `branch exec` exports as `PGARBOR_BRANCH`.
- A handle is resolved by branch id, so it follows renames. A handle from another database exits 65.
- `paths::Target` gains `env_branch`; `Target::branch` now holds only an explicit name.
