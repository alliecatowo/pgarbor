# Contract amendment: `SubPlanDef::plan_num`

PostgreSQL assigns `glob->subplans` sequence numbers to both sub-plans and materialized CTEs.
PGArbor stores sub-plans in `Plan::subplans` (indexed by `SubPlanDef::id`) and CTEs separately in
`Plan::ctes`. To match PostgreSQL 18.7 `EXPLAIN` labels (`InitPlan N` / `SubPlan N`) without
changing runtime indexing into `Plan::subplans`, `SubPlanDef` gains a 0-based `plan_num: u32` field
drawn from a shared `PlannerState::next_plan_num` counter incremented for both sub-plans and
materialized CTEs.

`SubPlanDef::is_initplan` now follows PostgreSQL `splan->parParam == NIL`: a sub-plan whose
correlation arguments all reference enclosing levels beyond its immediate owner (`levels_up > 0`)
is marked `is_initplan = true` while keeping `n_params = corr.args.len() as u32`. Callers that
require zero parameters (caching, parallel worker execution, `Materialize` row retention, initplan
costing) guard with `def.is_initplan && def.n_params == 0`.
