# Table locks come before the catalog lock

One transaction at a time writes the catalog of a branch (parallel DDL excepted), and `run_ddl` takes that
lock. A schema change or maintenance command takes its table locks before `run_ddl`, so that waiting for a
table keeps no unrelated schema change waiting. After the wait, `run_ddl` sees a committed catalog change and
starts the statement again.

- `CatalogTxn::plan_by_names` (pgarbor-catalog) gives the objects a `DROP` would remove without writing;
  the executor locks their tables first.
  `CatalogTxn::plan_owned` does the same for `DROP OWNED` and names the tables whose policies change.
- `LikeClauseParts::source` is the source relation of a `LIKE` clause, for the same purpose.

Known limits: a transaction block that already changed the catalog and then waits for a table keeps the
catalog lock, so other schema changes wait with it. PostgreSQL also locks the schema and type objects themselves; PGArbor has no such locks, so a
`CREATE` in a schema whose `DROP ... CASCADE` is waiting does not wait, and is dropped with the schema.
