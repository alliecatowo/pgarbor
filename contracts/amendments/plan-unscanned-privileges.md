# `Plan::unscanned`: privileges on relations the plan does not scan

`SELECT` privileges are checked when a scan is built. A plan that drops part of a query (`HAVING`
without aggregates or `GROUP BY` never reads its `FROM` and `WHERE`) would then drop the check too,
while PostgreSQL checks the range table of the whole statement.

`pgarbor_plan::plan::Plan` gains `unscanned: Vec<RulePrivilege>`, and `open_plan` checks every entry.
