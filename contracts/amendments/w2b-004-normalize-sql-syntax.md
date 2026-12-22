# Amendment: `NORMALIZE(src, form)` deparse flag

Status: landed with w2b-004.

## Change

- `pgarbor-sql::ir::FuncCallExpr` gains `sql_normalize: bool`, the sibling of `sql_extract`. The
  binder sets it on the `normalize(src, 'NFC'::text)` call produced from the unicode_normal_form
  keyword form; every other construction site sets `false`.
- `pgarbor-sql::deparse::expr` prints such a call as `NORMALIZE(src, NFC)` (PG `COERCE_SQL_SYNTAX`),
  not as `"normalize"(src, 'NFC'::text)`. A plain call `normalize(src, 'NFC')` is unchanged.
- Stored canonical text (`StoredExpr::sql`) of index expressions, defaults and checks that use the
  form therefore reads `NORMALIZE(raw, NFC)`, which is what `pg_get_indexdef` and the
  `Key (...)=(...)` duplicate-key detail print on PostgreSQL 18.6.
