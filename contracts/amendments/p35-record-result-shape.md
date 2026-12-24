# Anonymous record columns keep their field types for output

CONTRACT change: `ColumnInfo` gains `record_shape: i32` and `ColumnInfo::value_type()`.

PostgreSQL's record values carry their type, so `record_out` knows that a field is a composite type
with a dropped attribute. PGArbor's do not: the field types live in the shape named by the typmod of
the `record` column. RowDescription must report `type_mod = -1`, and printing with that lost the
shape, so `SELECT ROW(composite_value, 1)` printed an empty field for each dropped attribute.

`record_shape` holds the internal typmod of a `record` or `record[]` column (-1 otherwise).
Everything that prints or sends a column's values uses `value_type()`. `type_mod` is unchanged.
