# Statistics of the server and its databases

Supersedes more of pgarbor-catalog-07-statistics-fail-closed: `pg_stat_database`, `_database_conflicts`,
`_io`, `_wal`, `_slru`, `_bgwriter`, `_checkpointer` and `_archiver`, their functions and
`pg_stat_reset_shared`, `_slru` and `_backend_stats` answer. `pg_statio_*` still fail closed.

- New: `pgarbor_common::iocounts` (per-thread counts of file work, noted by the pager and the container)
  and `pgarbor_common::serverstats` (kept in `StatsStore`, in memory only).
- The log of a PGArbor file is its commit records: `pg_stat_wal` and the `wal` rows of `pg_stat_io` count
  them, 4096 bytes each. No full page images, no log buffers.
- All file work is done by client backends in the `normal` context; `pg_stat_io` pages have the file's page size.
- A checkpoint is what `CHECKPOINT` asks for; it writes nothing, as commits are durable already.
- There is no background writer, archiver, SLRU, recovery, temporary file or I/O timing: those numbers are
  what PostgreSQL shows when nothing happened.
- Sessions that share a thread keep their own counts: `SessionShared::io` holds what no statistics took yet, and
  `iocounts::give_back` returns it to the thread when the session runs again.
- Work of parallel workers' threads is not counted.
- Counts of a prepared transaction are kept until it is committed or rolled back, not across a restart.
- `pg_stat_recovery_prefetch` shows one row of zeros. `pg_wait_events` lists PostgreSQL's events.
- `pg_config` has PostgreSQL's names; only `VERSION` and `BINDIR` have a value, the others are `not recorded`.
- `NodeActual.buffers` and `ActualStats.planning_buffers`: `EXPLAIN (ANALYZE, BUFFERS)` shows the shared
  pages hit, read and written per node. The text format shows none for planning; other formats do.
