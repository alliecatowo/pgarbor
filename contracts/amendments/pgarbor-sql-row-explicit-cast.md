# pgarbor-sql: RowExpr records an explicit cast

`ir::RowExpr` gains `explicit_cast: bool` (PG `RowExpr.row_format`), set when a `ROW(...)` is cast to a named
composite type by an explicit cast. The deparser then writes `ROW(...)::type`, so stored expressions such as
`(ROW(1)::z).x` can be bound again.
