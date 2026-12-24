# StoredExpr::shapes (pgarbor-catalog), ColumnMark (pgarbor-sql IR)

PostgreSQL stores column numbers in a view's tree; PGArbor stores text. `StoredExpr::shapes` records, for
each relation and composite type a view depends on, its highest column number and the columns already
dropped when the text was written. Binding the text, a later column has no name and takes no place in a
column alias list; a column dropped since still takes its place. Older files have no shapes and bind as
before. `RangeColumn::mark` carries this through binding and marks names given by a column alias list, which
`pg_get_viewdef` keeps.
