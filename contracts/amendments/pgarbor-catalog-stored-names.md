# pgarbor-catalog: stored text resolves by recorded dependencies

- `CatalogEnv::enter_stored(sql, deps)` now takes effect on every env (returns `StoredScope`, not
  `Option`). While the scope lives, `path()` / `search_path()` are `pg_catalog` alone and unqualified
  user objects come from `deps`. Every binder of stored catalog text must enter it.
- `regconfig` and `regdictionary` constants record a dependency on their configuration or dictionary
  and resolve by it. A definition stored before that falls back to the session path.
- Every operator an expression applies is recorded: also the ones of `= ANY`, `IS DISTINCT FROM`,
  `NULLIF`, row comparisons, sub-link tests and `ORDER BY ... USING`. The `=` of a row comparison is
  not; it comes from the btree family of the ordering operator (`index_am::row_equality_operator`).
- Trigger WHEN conditions, `BEGIN ATOMIC` / `RETURN` bodies and expressions rewritten by a rename
  bind the same way.
- `pgarbor_sql::binder::expr_func::ProcInfo::arg_defaults` is `Vec<StoredExpr>` (was `Vec<String>`).
