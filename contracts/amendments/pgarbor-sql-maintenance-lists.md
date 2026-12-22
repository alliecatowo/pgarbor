# Amendment: VACUUM / ANALYZE table lists and column lists in `ExtraStatement::Maintenance`

Lane: settings-admin. Crate: pgarbor-sql (`extra_stmt.rs`, `parser_extra.rs`, `binder/utility.rs`, `binder/dispatch.rs`).

## Change
- `ExtraStatement::Maintenance` now holds `tables: Vec<MaintenanceTable>` instead of `table: Option<ObjectName>`
  and `columns: Vec<Ident>`. Each `MaintenanceTable { name, only, columns }` is one `[ONLY] name [*] [(column, ...)]`
  entry (or `ONLY (name)`), as PG's `relation_expr` and `opt_name_list` accept them.
- A `VACUUM` or `ANALYZE` statement with a column list, a comma, `ONLY` or `*` is parsed here (sqlparser cannot
  express these). Plain forms without those tokens stay with sqlparser.
- Legacy VACUUM keywords are read in PG's order (FULL, FREEZE, VERBOSE, ANALYZE), each at most once. A keyword
  left in the table position is a syntax error at that keyword.

## Behavior
- `VACUUM ANALYZE t` runs (VACUUM tag, no statistics yet) instead of 0A000.
- `VERBOSE` writes one INFO line per processed table (`vacuuming "db.schema.table"` / `analyzing "schema.table"`).
  The statistics lines PG adds are not produced.
- `VACUUM ONLY` of a partitioned table writes the WARNING `VACUUM ONLY of partitioned table "t" has no effect`.
- `SKIP_LOCKED` stays 0A000 (EXE-39): it needs lock-wait semantics that are not implemented.
