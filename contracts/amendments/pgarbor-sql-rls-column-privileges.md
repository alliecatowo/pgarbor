# pgarbor-sql: `AccessNeeded::rls_wrapper`

A table under row-level security binds as a sub-select. The new flag marks that entry so the planner
checks `SELECT` on the wrapped table for the columns the statement references (PG `ExecCheckPermissions`
looks at the query before the security quals are added), not for every column.
