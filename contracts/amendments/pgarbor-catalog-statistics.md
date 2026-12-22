# pgarbor-catalog-statistics

Supersedes `pgarbor-catalog-07-statistics-fail-closed`.

- `CatalogData` gains `stats: relation OID -> RelationStats` (persisted as `CatalogObject::Stats`):
  relpages/reltuples/relallvisible, index estimates, `pg_statistic` rows and extended statistics data.
- `ExtObject::Statistic` and `ObjClass::Statistic` hold `CREATE STATISTICS` objects.
- `pg_statistic`, `pg_statistic_ext[_data]` and `pg_stats*` are produced from these.
- `BoundStatement::Vacuum(BoundVacuum)` replaces `MaintenanceKind::Vacuum` and `::Analyze`;
  the executor (`pgarbor-exec/src/analyze`) collects the statistics.

Limits: tables beyond the sample size are sampled at even intervals, not randomly; relpages is
computed from the live rows. The `pg_mcv_list` bytes are PGArbor's own.
