# pgarbor-catalog: fields and calls for DDL catalog values

All new persisted fields have a serde default.

- `Column::dropped_layout`: length, by-value, alignment and storage a dropped column keeps for `pg_attribute`.
- `Constraint::detached`: a key detached with its partition keeps `connoinherit` false.
- `ColumnSpec::default_is_stable`: the executor computes the default once, as the column's missing value.
- `LikeObjectSource::Statistics`: `LIKE ... INCLUDING STATISTICS`. `Constraint` objects may also be EXCLUDE.
- `SessionInfo::pretty_expr`, `deparse::{constraintdef_pretty, indexdef_pretty}`: printing a stored expression
  without redundant parentheses takes the binder, as `pretty_viewdef` does.
- `deparse::ExprPrinter` is also taken by `statistics_definition`.
