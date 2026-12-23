# pgarbor-plan: run condition of a WindowAgg

`FilterNode` has `run_condition`: the predicate is the run condition of the `WindowAgg` below, which EXPLAIN names
`Run Condition`. It is executed as a filter; the window does not stop early.
