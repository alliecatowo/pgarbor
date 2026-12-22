# pgarbor-catalog: CREATE TABLE ... LIKE

`CreateTableExtra` gains `like: LikeExtras`. The binder expands a `LIKE` clause into ordinary
`ColumnSpec`s and `ConstraintSpec`s; `LikeExtras` carries what can only be attached to an existing
table and `create_table` applies it last:

- `indexes`: indexes backing no constraint (`IndexSpec::table` is filled in by the catalog).
- `comments`: column, constraint and key-index comments, addressed by name on the new table.
- `sources`: the source relations. Exec requires SELECT on each; the catalog requires USAGE on a
  composite type's row type.
