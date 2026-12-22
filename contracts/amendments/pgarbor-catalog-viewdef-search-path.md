# pgarbor-catalog: `SessionCatalog::print_viewdef`

`pretty_viewdef(env, rel, wrap_column) -> Result<Option<String>>` becomes
`print_viewdef(env, rel, pretty_paren, wrap_column)`. Every `pg_get_viewdef` of a stored view goes
through it, so that names are qualified for the caller's search_path as in PostgreSQL.
`Ok(None)` (the default for a session without a binder) means the stored text is used.
