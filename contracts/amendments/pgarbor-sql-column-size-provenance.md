# Stored-column provenance for pg_column_size

This amends the `FuncCallExpr` contract in `pgarbor-sql/src/ir/expr.rs`. The binder records
`packed_arg` for `pg_catalog.pg_column_size` (OID 1269) when its argument has a physical column
origin and is not a virtual generated column. Expression values retain the four-byte varlena header.
The executor uses the existing physical-size model for text and bytea with a stored-column origin.
The marker is internal and does not affect SQL deparsing, function lookup, or other calls.

`pg_column_compression` (2121) and `pg_column_toast_chunk_id` (6316) are marked the same way. For a column of a table
in FROM the planner adds two arguments; see amendment `exec-toast-values`.
