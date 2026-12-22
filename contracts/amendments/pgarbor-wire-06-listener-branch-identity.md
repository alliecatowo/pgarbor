# pgarbor-wire, pgarbor, pgarbor-cli: listeners are bound to a branch identity

- `ServerConfig` gains `branch_id: Option<BranchId>` (`with_branch_id`, `branch_ref`). When set, every
  connection is bound by it and `branch` is only the name the branch had. `None` keeps binding by name.
- `Database` gains `session_on` and `role_auth_on`, which take a `BranchRef` (name or id);
  `pgarbor::BranchRef` is re-exported.
- `pgarbor serve`, `branch serve` and `branch exec` bind by id. A listener therefore stays on its branch
  when `pgarbor_rename_branch()` renames it and another branch takes the name. All three exit 5 when the
  branch does not exist, instead of listening on nothing.
- `ControlConfig` gains `primary_branch_id`. `ListenerInfo` gains `branch_id` (absent in records of older
  servers); its `branch` is the name when the record was written.
- The control `listen` request also takes `branch_hint` and `db_uuid` from a handle. The serving process
  answers exit 65 when `db_uuid` is not its own database.
- Unchanged: `branch rename` and `branch delete` refuse (exit 7) a branch that has a listener.
