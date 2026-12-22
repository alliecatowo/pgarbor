# Amendment: CREATE TRANSFORM in the extensibility AST

Scope: `pgarbor-sql` `ext_stmt::ExtStmt` (lease family SQL-EXT) and `binder::ddl_ext`.

- Adds `ExtStmt::CreateTransform { or_replace, for_type, language, from_sql, to_sql }` and the
  `TransformFuncAst { name, args }` side record. Parsed by `parser_ext::parse_create_transform`
  (gram.y `CreateTransformStmt`: `FROM` and `TO` each at most once, at least one).
- Bound to the existing `ExtDdl::CreateTransform` (catalog `ext_language::create_transform`), so the
  catalog checks (42P17 function signatures and result types, 42710 duplicates) are unchanged.
- `DROP TRANSFORM` stays unsupported (0A000, SQL-14).
