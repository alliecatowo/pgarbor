# pgarbor-sql: GROUPING of an outer query level

`GroupingExpr` has `levels_up` (PG `agglevelsup`): its `args` are positions in the `GROUP BY` of that level. The planner
lifts such a call to its owner, as it does an aggregate of an outer query.
