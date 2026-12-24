# Table locks come before the catalog lock

One transaction at a time writes the catalog of a branch (parallel DDL excepted), and `run_ddl` takes that
lock. A schema change or maintenance command takes its table locks before `run_ddl`, so that waiting for a
table keeps no unrelated schema change waiting. After the wait, `run_ddl` sees a committed catalog change and
starts the statement again.

The statement does not sleep on the catalog lock with those table locks. The holder of the catalog lock may
lock the same table next, which PostgreSQL, having no such lock, lets it do. So `lock_ddl` asks without
waiting, and if the lock is taken gives back the table locks the statement took (`Txn::note_schema_lock`,
`Txn::yield_schema_locks`), waits until the catalog lock is free, keeps nothing and starts the statement
again. Locks of earlier statements stay. After ten rounds, or once output has left the statement, it waits
with the table locks, and can then be in a deadlock.

- `CatalogTxn::plan_by_names` (pgarbor-catalog) gives the objects a `DROP` would remove without writing;
  the executor locks their tables first.
  `CatalogTxn::plan_owned` does the same for `DROP OWNED` and names the tables whose policies change.
- `LikeClauseParts::source` is the source relation of a `LIKE` clause, for the same purpose.

Known limits: a transaction block that already changed the catalog and then waits for a table keeps the
catalog lock, so other schema changes wait with it. PostgreSQL also locks the schema and type objects themselves; PGArbor has no such locks, so a
`CREATE` in a schema whose `DROP ... CASCADE` is waiting does not wait, and is dropped with the schema.
