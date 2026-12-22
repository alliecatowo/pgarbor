# Branch administration from SQL

`SessionInfo` gains `branch_admin(BranchOp)`. PGArbor functions (not in `pg_proc`), each strict,
volatile and returning the affected branch or snapshot name:

| Function | Effect |
| --- | --- |
| `pgarbor_create_branch(name [, from_branch [, snapshot]])` | fork; `from_branch` defaults to the session's |
| `pgarbor_rename_branch(name, new_name)` | rename |
| `pgarbor_delete_branch(name)` | delete (restorable from the CLI) |
| `pgarbor_reset_branch(name [, from_branch])` | replace data with the parent's or `from_branch`'s head |
| `pgarbor_reset_branch_to_snapshot(name, snapshot)` | replace data with one of its snapshots |
| `pgarbor_create_snapshot(branch, snapshot)` | named snapshot of the branch head |

Rules:

* Superuser or owner of the current database, else 42501. A branch holds every database of the file,
  so a database owner can change other databases' data through reset and delete.
* Roles are per branch, so the same role name must also be superuser or database owner in every
  other branch the call changes (reset, delete, rename, snapshot) or copies from (create, reset
  source), else 42501. `SessionControl::branch_admin` takes that role name for the check.
* None can be rolled back: 25001 inside a transaction block (also a multi-statement query), 25006 in
  a read-only transaction. A statement that fails later keeps the changes already made.
* 55006 to delete or reset the session's own branch, or one other sessions are connected to. There is
  no force option.
* Everything else (duplicate names, unknown branches, the default branch) errors as in the CLI.
