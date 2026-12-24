# RangeEntry records a written alias

`pgarbor_sql::ir::RangeEntry` gains `written_alias: bool` (PG `rte->alias != NULL`). It is set for
`JSON_TABLE` and `XMLTABLE` in FROM, so their definition prints an alias equal to the default name,
as PostgreSQL does. Stored text is unchanged in form: views written earlier print as before.
