# `FuncCallExpr::packed_arg` carries the column's storage

`packed_arg` changes from `bool` to `Option<Option<u8>>`: `Some` for `pg_column_size` of a stored
table column, holding its `attstorage` override. The executor needs it to tell whether TOAST would
compress the value or move it out of line.
