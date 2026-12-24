# Cumulative statistics of tables, indexes and functions

Supersedes part of pgarbor-catalog-07-statistics-fail-closed: counts are now collected
(`pgarbor_common::relstats`), so the `pg_stat_*_tables`, `_indexes` and `_user_functions` views and their
`pg_stat_get_*` functions answer. `pg_statio_*`, I/O, WAL, SLRU and server statistics still fail closed.

- `SessionInfo::statistics` and `ExecTxn::stats` (both default `None`).
- `FollowUp::DropStats { function, oid }`.
- The counts live in memory: a database opened again starts from zero.
