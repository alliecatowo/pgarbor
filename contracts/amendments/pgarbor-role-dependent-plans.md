# pgarbor-sql / pgarbor-plan: statements bound for one role, and row-lock privileges

Row-level security is applied while a statement is bound, for the current role and its `row_security` setting.
`BindOutput`, `BoundPrepare` and `Plan` gain `depends_on_role`: set when the statement, or a SQL function inlined
into its plan, uses a table with row-level security (PG `Query::hasRowSecurity`, `PlannedStmt::dependsOnRole`).
A prepared statement with the flag is bound again once either differs, and after any catalog change; a generic
plan with it is dropped once the role does.

`AccessNeeded::lock` marks the range entries whose rows a locking clause locks, also those inside a view or a
sub-select. Each needs `UPDATE` on its relation or view (inside a view, for the view's owner). The plan carries
these checks in `Plan::unscanned`, which `open_plan` makes before the scans, so they apply whether or not a
row is locked.
