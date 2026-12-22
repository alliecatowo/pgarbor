# pgarbor-sql: REINDEX option list (w1a-014)

- `ExtraStatement::Reindex` gains `options: Vec<MaintenanceOption>`, the parenthesized
  `REINDEX (...)` list parsed like VACUUM / ANALYZE options. Previously this form was 0A000.
- The binder checks the list as PG `ReindexParseOptions` does: `VERBOSE` and `CONCURRENTLY` take a
  Boolean (42601), `TABLESPACE` takes a name checked with the same rules as `ALTER INDEX ... SET
  TABLESPACE` (42704 / 22023), and any other name is 42601 at its position.
- `VERBOSE` emits the INFO lines PG emits (`index "..." was reindexed`, `table "..." was reindexed`)
  without PG's CPU timing detail.
