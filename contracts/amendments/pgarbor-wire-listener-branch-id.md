# pgarbor-wire: a listener is bound to a branch id

- `Server::start` resolves `ServerConfig::branch` once; a missing or deleted branch now fails there.
- `Shared` gains `branch: BranchId` and `Shared::new` takes it. Authentication and session setup use
  it, so a listener follows its branch through renames and never serves a later branch that reuses
  the name. After the branch is deleted, new connections get a FATAL error.
- `Database` gains `branch_id`, `session_by_id` and `role_auth_by_id`.
