# pgarbor-sql: `GroupBy` keeps the clause as it was written

`GroupBy` has two more fields:

- `written: Vec<GroupingItem>`: the items of a `GROUP BY` with grouping sets (`Keys`, `Rollup`, `Cube`, `Sets`),
  with indexes into `exprs`. Only the text of stored queries reads it; `sets` is still what is executed.
- `distinct`: `GROUP BY DISTINCT`. `sets` is already free of duplicates.

`ColumnNamer::grouping_key(index)` names an argument of `GROUPING` for callers that know the grouping keys
(EXPLAIN). It returns `None` by default.
