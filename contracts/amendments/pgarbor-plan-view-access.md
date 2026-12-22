# pgarbor-plan / pgarbor-sql: view privileges

`AccessNeeded` gains `view: Option<Oid>` (the view a subquery entry expands) and `Plan` gains
`view_access: Vec<ViewAccess>`. The executor checks `SELECT` on each view before the plan runs, and the
relations a view reads carry its owner in `check_as` (PG `checkAsUser`), unless it is `security_invoker`.
