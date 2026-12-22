# pgarbor-exec / pgarbor-core: rows written by a nested command

PostgreSQL refuses to write a row that a command nested in the running one (a BEFORE trigger's or a
volatile function's) already wrote: 27000 `tuple to be updated was already modified by an operation
triggered by the current command`.

- `pgarbor_core::overlay::ReadView::written(key)`: whether the transaction wrote `key` after the view was
  opened, rolled-back writes aside. A write that stored the same value counts.
- `build::open_plan` also opens a read view for a writing plan whose target has BEFORE triggers or that
  calls a volatile user function. `rowstore::check_not_self_modified` tests rows against it before they
  are locked and again before they are written.
- `EpqPolicy::merge`: the writer is a MERGE, whose 27000 message says `updated or deleted`.
- `error::tuple_already_modified(change)`, `dml_delete::apply_delete(.., change)`: the word for the change.
- `ConflictState::touched` holds `(table, rowid)`: row ids are per table and a partitioned target has many.
- A referential action opens its own view, runs as the owner of the referencing table, counts in
  `pg_trigger_depth()`, and adds its statement as context to every error.
- Trigger and event trigger functions may be `SECURITY DEFINER` and have `SET` clauses (this lifts the
  limit in `aiw-256-row-triggers.md`).
