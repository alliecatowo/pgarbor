# StoredExpr::shapes (pgarbor-catalog), ColumnMark (pgarbor-sql IR)

PostgreSQL stores column numbers in its trees; PGArbor stores text. `StoredExpr::shapes` records, for each
relation and composite type a view, SQL-standard function body or stored expression (a default, a check)
depends on, its highest column number and the columns already dropped when the text was written. Binding the
text, a later column has no name and takes no place in a column alias list, a column dropped since still
takes its place, and the fields of a `ROW(...)` of a named type are matched by column number. A text printed
again after a rename records the columns there are then, except that a composite type keeps its width.
`RangeColumn::mark` carries this through binding and marks names given by a column alias list, which
`pg_get_viewdef` keeps. Older files have no shapes and bind as before.
