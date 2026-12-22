# pgarbor-sql: CTE column collations

`RangeKind::Cte`, `CteEntry` and `CteRef` carry `collations` (one per column, 0: none known), so
input collation reaches a reference to a CTE column.
