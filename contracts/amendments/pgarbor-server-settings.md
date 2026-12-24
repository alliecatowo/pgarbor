# Server settings

PostgreSQL 18.6 lets the server's settings be given at start and changed with `ALTER SYSTEM`; which
commands write a table's estimates depends on one of them (`autovacuum`).

- `pgarbor::OpenOptions::settings` (new field, `-c name=value`). `pgarbor serve -c` fills it.
- `ALTER SYSTEM SET | RESET` stores entries in the branch directory (`Mauto_conf`, one set for the whole
  file). `pg_reload_conf()` and the next open put them in force; sessions follow at their next statement.
  Parameters that take a restart are refused with 0A000 `GUC-ALTER-SYSTEM-RESTART`.
- `BoundStatement::AlterSystem`, `ExtraStatement::AlterSystem` (new variants).
- An index build writes the table's `relpages`, `reltuples` and `relallvisible` while `autovacuum` and
  `track_counts` are on and the table does not set `autovacuum_enabled = false`. Recorded cases and tests
  whose expected values come from a server with `autovacuum = off` open their database with that setting.
