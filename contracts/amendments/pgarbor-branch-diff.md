# pgarbor: schema diff of a branch

`Database::diff_branch(name, base)` and `pgarbor branch diff <NAME> [--against BRANCH | --snapshot LABEL]`
list the schema changes that lead from a base state to the head of `<NAME>`, in the `postgres` database.
The base is the retained fork point by default, so changes made on the source after the fork are not
listed. Both states are read from one storage snapshot; the command does not write to the file.

- Objects are matched by name: a rename shows as removed plus added.
- Table rows are not compared. Neither are object kinds outside `pgarbor_catalog::diff`
  (for example policies, triggers and rules), so "no schema changes" does not cover them.
- A missing, unrecorded or released fork point is 55000. Unknown branches and snapshots keep their
  usual errors. A branch with several databases is 0A000 (BR-06).

New: `DiffBase`, `BranchManager::diff_roots`, `BranchDiff`, the `BranchCommand::Diff` variant, the
`BranchDiffReport` JSON, and `Serialize` on `SchemaChange` and `ChangeKind`.
