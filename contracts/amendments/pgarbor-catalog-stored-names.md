# pgarbor-catalog: stored text resolves by recorded dependencies

- `CatalogEnv::enter_stored(sql, deps)` now takes effect on every env (returns `StoredScope`, not
  `Option`). While the scope lives, `path()` / `search_path()` are `pg_catalog` alone and unqualified
  user objects come from `deps`. Every binder of stored catalog text must enter it.
- Text search configurations and dictionaries have no dependency class yet, so they still use the
  session path.
- `pgarbor_sql::binder::expr_func::ProcInfo::arg_defaults` is `Vec<StoredExpr>` (was `Vec<String>`).
