# Deferred constraints and AFTER events

Foreign-key checks, referential actions and rechecks of deferrable unique constraints are row events
(`pgarbor_exec::after`) that fire when the query that caused them ends, or at COMMIT when the
constraint is deferred, as PostgreSQL's AFTER triggers do.

- `StmtState::after` (events of the running query) replaces `StmtState::pending_fk`.
  `PlanStream::fetch` fires them after the plan's last row; `COPY FROM` after its last line.
  `fk::{after_insert, after_update, after_delete, run_pending}` and `PendingFkCheck` are gone.
- `StmtState::deferred` (`after::DeferredState`) holds the transaction's postponed events and the
  `SET CONSTRAINTS` modes. The session owns it, lends it to each statement and tells it about
  savepoints; `txn_block::end_transaction` fires what is left before it commits.
- `IndexDesc::deferrable`. A row whose key may be a duplicate in such an index gets an entry with the
  rowid suffix that non-unique indexes use, until its recheck makes it the key's owner. Suffixed
  entries of non-NULL keys in a unique index are never committed, so the committed format is unchanged.
- `BoundStatement::SetConstraints`: names are resolved by the executor.
- `CatalogEnv::namespace_for_use`: explicit schema lookup with the USAGE check.
