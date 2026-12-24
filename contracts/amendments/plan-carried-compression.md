# pgarbor-plan: values that keep their compression method

- `UpdateSpec.carried: Vec<(i16, BoundExpr)>`: for `SET column = other_column` where the two columns are declared
  with different methods, the method of the value over the input row. Empty for MERGE.
- The source query of `INSERT ... SELECT`, `CREATE TABLE AS` and the filling of a materialized view gets extra
  columns named `CARRIED_PREFIX` + target `attnum` after its own, under the same condition. The executor takes
  them off before the row is written. `EXPLAIN VERBOSE` shows them, which PostgreSQL does not.
- A temporary table, which has no TOAST relation, still records the compression method of its values; their number is 0.
