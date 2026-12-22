# Stored queries qualify the columns of enclosing queries

A stored definition is text that is bound again on each use, so a name in it must not change its meaning.
A single-table view printed `SELECT id FROM t WHERE EXISTS (SELECT 1 FROM other WHERE other.id = id)`: the
last `id` was `t.id`, but reads back as `other.id`.

**pgarbor-sql, `ColumnNamer`.** `outer_column` prints a reference made inside a nested query, always with the
relation name (PG `get_variable` with the nested query's `varprefix`). `column_name` is the bare name of the
same reference. `refnames` lists the relation names a nested query may not reuse. The defaults return
nothing, so a namer that does not know its relation cannot print an ambiguous name. An ORDER BY or DISTINCT ON
column is qualified when another output column has its name (PG `varInOrderBy`).

**pgarbor-catalog, `ExprRewriter`.** `rewrite_query` (view queries, policy conditions) and
`rewrite_routine_body` (SQL-standard bodies) replace `rewrite` for these texts after a relation or column was
renamed or moved. They get the catalog before and after the change: the text is bound in the first and
printed with the names of the second. Schema, type and function changes still go through `rewrite`.

**pgarbor-catalog, `CatalogCache::with_upgrade`.** A function every snapshot read from storage passes through.
The embedded API installs `pgarbor_sql::rewrite::qualify_stored_definitions`, which adds the missing
qualifiers to views and policies stored by older versions. This is exact: those versions left out the qualifier
only for columns of the outermost level, and qualified every column of a nested query. The storage format does
not change, and the new text is written when the definition is next stored. A definition that an older version
already printed again after a rename has lost the reference and must be created again.
