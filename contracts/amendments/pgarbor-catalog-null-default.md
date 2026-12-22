# StoredExpr gains `null_const`

`StoredExpr::null_const` (not serialized) is set by the binder when a stored expression binds to a bare
NULL constant. CREATE TABLE, ADD COLUMN and SET DEFAULT then create no `pg_attrdef` row (SET DEFAULT
removes an existing one), as PostgreSQL does. Generation expressions are not affected.
