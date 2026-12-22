# Exported snapshots

`Txn::export_snapshot() -> Result<String>` keeps the transaction's snapshot in the engine under PostgreSQL's
identifier form (`%08X-%08X-%d`) until the transaction ends. `Txn::import_snapshot(id)` makes it the first
snapshot of another transaction of the same branch and database, with PostgreSQL's restrictions. Used by
`pg_export_snapshot()` and `SET TRANSACTION SNAPSHOT`; a SERIALIZABLE import registers with the SSI tracker
like any other first snapshot.
