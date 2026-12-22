# pgarbor-catalog-statistics

Supersedes `pgarbor-catalog-07-statistics-fail-closed`.

- `CatalogData` gains `stats: relation OID -> RelationStats` (persisted as `CatalogObject::Stats`):
  relpages/reltuples/relallvisible, index estimates, `pg_statistic` rows and extended statistics data.
- `ExtObject::Statistic` and `ObjClass::Statistic` hold `CREATE STATISTICS` objects.
- `pg_statistic`, `pg_statistic_ext[_data]` and `pg_stats*` are produced from these.
- `BoundStatement::Vacuum(BoundVacuum)` replaces `MaintenanceKind::Vacuum` and `::Analyze`;
  the executor (`pgarbor-exec/src/analyze`) collects the statistics.

Tables beyond the sample size give a uniform random sample of bounded memory. Its generator starts from
the table's OID, so ANALYZE of the same rows gives the same statistics; PostgreSQL's vary from run to run.
Even intervals would not do: they see one value of a column that alternates with the row number.

Limits: a TOAST page is taken to hold four chunks, so a table of values shorter than a chunk shows more
TOAST pages than PostgreSQL. The `pg_mcv_list` bytes are PGArbor's own.
Btree deduplication and the page splits of GIN, GiST and SP-GiST are not simulated in index sizes.
