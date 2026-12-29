# Sequence block I/O statistics in `pg_statio_*_sequences` (catalog, exec)

Supersedes the `pg_statio_*_sequences` fail-closed clause of
`contracts/amendments/pgarbor-catalog-block-statistics.md`:

- `pgarbor-exec` records genuine per-access sequence block fetch/hit counters via
  `stat_counts::reads(ex, seq_oid)` in `nextval`/`setval` and default `nextval` evaluation.
- `pg_statio_*_sequences` reports those real counters rather than synthetic zeros or `CAT-39`.
