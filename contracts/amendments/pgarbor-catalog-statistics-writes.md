# pgarbor-catalog-statistics-writes

Planner statistics are written without the schema-change lock and are no change of the catalog.

- **Where.** The same rows as before (space 1, kind `s`, one per relation) in the branch's tree. New: space-3 key
  `cat:stats`, a `u64` stamp. A commit that writes a statistics row stores its commit number there (before the
  commit, the writing transaction has a random value). `CatalogData::stats_stamp`; `CatalogCache` keys on the
  catalog version and the stamp; `cat:version` does not change.
- **Who writes.** ANALYZE, VACUUM, TRUNCATE, index builds and the `pg_restore_*_stats` functions, holding the lock
  of the table (`pgarbor-exec/src/analyze/store.rs`): they read the committed row, change it and write it with
  `put_fresh` (no key lock, no 40001). DDL does the same through `CatalogTxn`.
- **Who sees.** A row is part of its transaction: visible after COMMIT, gone after ROLLBACK. Snapshots,
  branches, checkpoints, prepared transactions, time travel and undo treat it as any other row of the branch. A
  branch has its own statistics from its fork on. Cached plans are made again after new statistics. `branch compare`
  skips the rows and the stamp.
- **Older files** have no `cat:stats` (stamp 0). **Older builds** read a new file correctly: they ignore the
  stamp and load the rows with the catalog, so no feature bit is needed.

Differences from PostgreSQL that remain: the sizes in `pg_class` roll back with the transaction (PostgreSQL
updates them in place); a run of autovacuum is a commit of the branch, which moves its commit number.
VACUUM still takes the schema lock to move `datfrozenxid` or to clear a sticky flag of `pg_class`.
