# pgarbor-catalog-statistics-writes

Planner statistics are written without the schema-change lock and are no change of the catalog.

- **Where.** The same rows as before (space 1, kind `s`, one per relation) in the branch's tree. New: space-3 key
  `cat:stats`, a `u64` stamp. A commit that writes a statistics row stores its commit number there. Before the
  commit, the writing transaction has a random value under `cat:stats:own`, which no commit keeps, and goes on
  reading `cat:stats` as others commit it. `CatalogData::stats_stamp` holds both; `CatalogCache` keys on the
  catalog version and the two stamps; `cat:version` does not change.
- **Index sizes.** The size of an index is in the row of its table and also in a row of the same kind under the
  index's own OID, which is the one that counts. Indexes of one table are built at the same time (SHARE lets SHARE
  through), and the last one to commit replaces the row of the table; the rows of the indexes stay. Loading the
  catalog puts them into the row of the table.
- **Who writes.** ANALYZE, VACUUM, TRUNCATE, index builds and the `pg_restore_*_stats` functions, holding the lock
  of the table (`pgarbor-exec/src/analyze/store.rs`): they read the committed row, change it and write it with
  `put_fresh` (no key lock, no 40001). DDL does the same through `CatalogTxn`.
- **Who sees.** A row is part of its transaction: visible after COMMIT, gone after ROLLBACK. Snapshots,
  branches, checkpoints, prepared transactions, time travel and undo treat it as any other row of the branch. A
  branch has its own statistics from its fork on. Cached plans are made again after new statistics. `branch compare`
  skips the rows and the stamp.
- **Older files** have no `cat:stats` (stamp 0). **Older builds** read a new file correctly: they ignore the
  stamp and load the rows with the catalog, so no feature bit is needed.

**The lock of the schema.** VACUUM and ANALYZE take it only to clear a flag of `pg_class` that nothing sets any
more, and VACUUM to move `datfrozenxid`. Both come last, and neither waits (`ExecTxn::try_lock_ddl`): when
another transaction holds the lock or has changed the catalog since the snapshot, the next run does it.

**The row updated in place.** Before it, VACUUM and ANALYZE do wait for a transaction that is writing the table's
`pg_class` row, and VACUUM the database's `pg_database` row, as PG `heap_inplace_lock` does
(`ExecTxn::wait_for_inplace_update`, which keeps no lock). Autovacuum does not wait and leaves the row alone.

Differences from PostgreSQL that remain:
- The sizes in `pg_class` roll back with the transaction; PostgreSQL updates them in place. Here they are fields
  of the statistics row, which is an ordinary row. To keep them past a rollback they would need storage that is
  written outside the transaction, with its own rules for branches, reset, history and crash, or a second commit
  after every rollback. This amendment has neither.
- A run of autovacuum is a commit of the branch, which moves its commit number.
