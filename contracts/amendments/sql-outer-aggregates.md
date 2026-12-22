# Aggregates evaluated by an enclosing query

`QueryScope::sublink_ctx` (crate `pgarbor-sql`) holds the context of the expression whose sub-select is
being bound. The placement check of an aggregate uses the clause of the level that evaluates it, so a call
with `levels_up > 0` reads the context from the owning scope.

The planner (crate `pgarbor-plan`) replaces such a call, when it plans the owning level, by
`Column{levels_up, rt_index: OUTER_AGG_RT + i, attnum: 1}` where `i` indexes `PlannerState::outer_aggs`.
From there it is a correlated column. `subplan::make_subplan` puts the call itself in `SubPlanRef::args`, and
`setrefs` finds it among the results of the level's Aggregate node.

`levels_up` counts binder scopes. A WITH query and the arms of a set operation open one scope each, beside
the body of the query that owns them, so neither adds a level. `PlannerState::level_above` and `levels_below`
count planner levels the same way.
