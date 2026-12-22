# Amendment: expression index keys record their derived collation

## Change

- `ddl::spec::IndexKeySpec` and `model::index::IndexKey` gain `expr_collation: Oid`, the collation the
  expression of an expression key derives (PostgreSQL's `exprCollation`), 0 for that of its type and for
  column keys. `IndexKey` reads it as 0 from older files.
- The binder assigns collations to index expressions before it takes the key collation from them.
  `pg_get_indexdef` prints `COLLATE` only where the key collation differs from the derived one.
- `ALTER TABLE .. ALTER COLUMN .. TYPE .. COLLATE` gives the new collation to expression keys that had
  the column's, and builds those indexes again.
