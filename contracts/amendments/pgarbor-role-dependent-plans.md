# pgarbor-sql / pgarbor-plan: statements bound for one role, and row-lock privileges

Row-level security is applied while a statement is bound, for the current role and its `row_security` setting.
`BindOutput` and `BoundPrepare` gain `depends_on_role`: set when the statement uses a table with row-level
security (PG `Query::hasRowSecurity`). A prepared statement with the flag is bound again once the role or
`row_security` differs, and after any catalog change.

`AccessNeeded::lock` marks the range entries whose rows a locking clause locks, also those inside a view or a
sub-select. Each needs `UPDATE` on its relation or view (inside a view, for the view's owner). The plan carries
these checks in `Plan::lock_access`, which `open_plan` makes before the scans, so they apply whether or not a
row is locked.
