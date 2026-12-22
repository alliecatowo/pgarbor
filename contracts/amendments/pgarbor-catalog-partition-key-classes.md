# pgarbor-catalog: collations and operator classes of partition keys

`PartitionKey` gains three lists, all `#[serde(default)]`, so catalogs written before this change load
unchanged:

- `expr_collations`: the collation of each key expression, parallel to `exprs`. Missing means the
  collation in `collations` (catalogs written before this change keep each expression's own collation
  there), else the default collation of the expression's type.
- `collations`: the `COLLATE` written on each key item, parallel to `columns`. 0 or missing means none.
- `opclasses`: the operator class written on each key item, parallel to `columns`. 0 or missing means
  the default class of the key type.

`PartitionKeyItemSpec` carries the same facts from the binder (`expr_collation`, `collation`,
`opclass`). `b COLLATE "C"` and `(b COLLATE "C")` are column keys, as in PostgreSQL, not expressions.

`partition::key_items` is the one reader: it resolves the defaults and gives what
`pg_partitioned_table.partcollation` and `partclass` show.

An operator class is accepted only when `partition::supports_opclass` finds that it orders or hashes the
type the way bounds are compared. Any other class, and an ICU or nondeterministic collation, is refused
with 0A000 (SQL-30, SQL-14).
