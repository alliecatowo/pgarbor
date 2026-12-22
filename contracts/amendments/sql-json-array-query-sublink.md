# Amendment: JSON_ARRAY subquery over structured values

The parser emits a single query argument for SQL/JSON JSON_ARRAY. The binder
inspects the bound query's output type and uses `SubLinkKind::JsonArray` for
array- and composite-valued rows. The executor drives that query once and
feeds its first column into PostgreSQL's built-in strict JSON aggregate.
Scalar query inputs continue through the existing SQL-array constructor path.
