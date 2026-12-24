# pgarbor-catalog: unqualified type names search the temp schema

`CatalogEnv::lookup_type` (crates/pgarbor-catalog/src/resolve.rs, marked CONTRACT) now walks
`path().effective_for_relations` instead of `path().effective` for an unqualified name.

PG `TypenameGetTypidExtended(typname, temp_ok = true)` walks the active search path, which holds the
session's temp schema first when it exists. A temp table's row type is therefore named by its table
name (`CREATE TEMP TABLE t (...); SELECT row(...)::t`). Operators still never search the temp schema
(`OpernameGetOprid`). The search_path module comment that said types never search it is corrected.
