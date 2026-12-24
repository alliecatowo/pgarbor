# StoredExpr::shapes (pgarbor-catalog)

PostgreSQL stores a row's fields by column number; PGArbor stores text. `StoredExpr::shapes` records, for
each relation and composite type a view, SQL-standard function body or stored expression (a default, a check) depends on, its highest column
number and the columns already dropped when the text was written. Binding the text, the fields of a
`ROW(...)` of a named type are matched by column number. Older files have no shapes and bind as before.
