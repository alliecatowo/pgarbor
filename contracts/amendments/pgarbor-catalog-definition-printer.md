# Stored definitions are printed for the session that asks

PostgreSQL prints stored definitions with the names the current `search_path` needs. The catalog stores canonical
text written under the path of the creating statement, so it has to be bound and printed again.

- `pgarbor_catalog::printer` defines `DefinitionPrinter` (bind stored text and print it for an environment),
  `TextOwner` (what the text's columns and variables come from) and `PrintStyle` (pretty, wrap column).
- `CatalogEnv` carries the printer (`with_printer`). `CatalogEnv::print_stored` and `print_rule` are the only way
  definition functions and catalog columns turn a `StoredExpr` or `Rule` into shown text. Text that names nothing
  outside `pg_catalog` is returned as stored while `pg_catalog` comes first on the path.
- `CatalogEnv::for_listing` is for scans: a definition that no longer binds is listed as it was written, so it does
  not hide the other rows. The `pg_get_*` functions report the error.
- `pgarbor_sql::printer::SqlPrinter` is the implementation; every session environment installs it.
- `SessionInfo::pretty_viewdef` and `pretty_rule` (amendment pgarbor-sql-pretty-viewdef) are gone; the printer
  covers them, and pretty CHECK, index, trigger and `pg_get_expr` text as well.
- `pg_get_viewdef(rel, true)` of a system view is printed pretty when its text binds, else as recorded.

The stored form does not change, so files of older versions read as before.

`TextOwner::Argument(type)` is the default of a parameter of that type. Like a constant it names no column; a
`ROW(...)` in it is printed with a field for each attribute the composite type has now.
