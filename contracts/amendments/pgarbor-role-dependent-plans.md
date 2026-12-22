# pgarbor-sql / pgarbor-plan: statements bound for one role

Row-level security is applied while a statement is bound, for the current role and its `row_security` setting.
`BindOutput`, `BoundPrepare` and `Plan` gain `depends_on_role`: set when the statement, or a SQL function inlined
into its plan, uses a table with row-level security (PG `Query::hasRowSecurity`, `PlannedStmt::dependsOnRole`).
A prepared statement with the flag is bound again once either differs; a generic plan with it is dropped once
the role does.
