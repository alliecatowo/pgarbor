# pgarbor-sql: `RangeKind::Computed`, `JoinKind::Semi` and `JoinKind::Anti`

`RangeKind::Computed { exprs, members }` is a range entry that only the planner makes. It takes the place of the entry
of a sub-query that was merged into the query around it.

- `exprs` are the columns of that sub-query that are still read by name, as `(attnum, expression)`. The expressions are at
  the level of the entry itself and may name other entries of the same range table, also other `Computed` ones.
- `members` are the `FROM` entries that took the place of the sub-query (PG `phrels`).
- No `FROM` item refers to such an entry, with one exception: an entry without columns, expressions and members is the one
  row of a sub-query without `FROM` (PG `RTE_RESULT`) and may be a member.

The binder makes none, a stored definition holds none, and `deparse` refuses one as an internal error. Walkers of a range
table visit `exprs` like the other terms of an entry.

`JoinKind::Semi` and `JoinKind::Anti` are joins that only the planner makes, from `EXISTS`, `NOT EXISTS` and `IN` in the
condition of a join. Their rows are those of the left side; the entries of the right side are not visible above.
