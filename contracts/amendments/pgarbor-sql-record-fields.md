# pgarbor-sql: WITH frame entries carry the fields of record columns

`CteEntry` gains `record_fields`, so that a field of a `record` column of a WITH query can be
selected (PG `expandRecordVariable`). `FuncCallExpr::sql_normalize` now marks any call written in
SQL syntax that has no flag of its own (`deparse::sql_syntax`).
