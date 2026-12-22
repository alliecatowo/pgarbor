# pgarbor-sql: `MaintenanceKind::ReindexMultiple`

`MaintenanceKind` gains `ReindexMultiple(command)` for non-concurrent `REINDEX SCHEMA | DATABASE |
SYSTEM`, which PostgreSQL refuses inside a transaction block or function under that command name.
