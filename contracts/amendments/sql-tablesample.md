# TABLESAMPLE in the bound IR

- `RangeKind::Relation` gains `sample: Option<Box<TableSample>>`; new `TableSample` and `SampleMethod`.
  Only tables, materialized views and partitioned tables carry it.
- The parser passes the clause to the binder as NUL-named marker table hints.
- `SqlState` gains `INVALID_TABLESAMPLE_ARGUMENT` (2202H) and `INVALID_TABLESAMPLE_REPEAT` (2202G).
