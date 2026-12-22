# Amendment: CREATE TRANSFORM in the extensibility AST

Scope: `pgarbor-sql` `ext_stmt::ExtStmt` (lease family SQL-EXT). The `pg_transform` relation now lists `ExtObject::Transform` rows
(`vrel::pg_ext::PgTransform`) instead of being an unsupported stub. and `binder::ddl_ext`.

- Adds `ExtStmt::CreateTransform { or_replace, for_type, language, from_sql, to_sql }` and the
  `TransformFuncAst { name, args }` side record. Parsed by `parser_ext::parse_create_transform`
  (gram.y `CreateTransformStmt`: `FROM` and `TO` each at most once, at least one).
- Bound to the existing `ExtDdl::CreateTransform` (catalog `ext_language::create_transform`), so the
  catalog checks (42P17 function signatures and result types, 42710 duplicates) are unchanged.
- Adds `ExtStmt::DropTransform { if_exists, for_type, language, cascade }` (gram.y `DropTransformStmt`),
  bound to `ExtDdl::DropTransform`.
