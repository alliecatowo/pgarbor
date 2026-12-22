# EXPLAIN of session planner settings

- `pgarbor_plan::explain_plan`, `explain_fmt::render` and `explain_fmt::render_analyze` take an
  `ExplainSession`: the planner switches the plan was made with (a node of a switched-off kind prints
  `Disabled: true`) and the parameters `EXPLAIN (SETTINGS)` lists.
- `GucAccess::explain_settings` supplies those parameters, in the order they left their defaults.
- EXPLAIN now plans with the session's `enable_*` parameters, like execution does.
