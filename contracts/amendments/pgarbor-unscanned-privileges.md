# Privileges that no scan checks

PostgreSQL checks the range table of a statement when it starts, whether or not a relation is scanned.
PGArbor checks `SELECT` where a scan opens, so the plan carries the rest in `Plan::unscanned`, which
`open_plan` checks after the target of a write and before the scans:

- what the plan leaves out: the FROM and WHERE of a HAVING query without grouping, a scan or join whose
  condition is never true, a partitioned table without a partition left. A view counts with its own ACL, a
  table behind a row security wrapper with the columns read of the wrapper.
- `UPDATE` on a relation or view whose rows are locked. `AccessNeeded::lock` marks the range entries, also
  those inside a view, where the check is made for the view's owner (`check_as`), as for `SELECT`.

A sub-select that constant folding removes is not checked, as in PostgreSQL.
