# pgarbor-catalog-statistics

Supersedes `pgarbor-catalog-07-statistics-fail-closed`.

- `CatalogData` gains `stats: relation OID -> RelationStats` (persisted as `CatalogObject::Stats`):
  relpages/reltuples/relallvisible, index estimates, `pg_statistic` rows and extended statistics data.
- `ExtObject::Statistic` and `ObjClass::Statistic` hold `CREATE STATISTICS` objects.
- `pg_statistic`, `pg_statistic_ext[_data]` and `pg_stats*` are produced from these.
- `BoundStatement::Vacuum(BoundVacuum)` replaces `MaintenanceKind::Vacuum` and `::Analyze`;
  the executor (`pgarbor-exec/src/analyze`) collects the statistics.

- Index builds, REINDEX, CLUSTER, table rewrites, REFRESH MATERIALIZED VIEW and TRUNCATE change the
  recorded sizes as PostgreSQL does with `autovacuum = off` (`pgarbor-exec/src/analyze/sizes.rs`).
  They write the catalog only when a size changes. TRUNCATE takes the catalog lock only for a table
  whose sizes are recorded, so an index created on an empty table still shows its first pages after it.
- Index, predicate and statistics expressions are evaluated as the table's owner, under
  `pg_catalog, pg_temp`, in a security-restricted operation.

Limits: tables beyond the sample size are sampled at even intervals, not randomly; relpages is
computed from the live rows. The `pg_mcv_list` bytes are PGArbor's own. Plain VACUUM always refreshes the
index sizes, because dead rows are not known; PostgreSQL leaves a btree alone when there are none.
Btree deduplication and the page splits of GIN, GiST and SP-GiST are not simulated in index sizes.
