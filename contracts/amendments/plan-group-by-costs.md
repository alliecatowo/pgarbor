# plan: grouping by cost, resjunk columns in EXPLAIN VERBOSE

* `contracts/crates/pgarbor-plan.md` says GROUP BY hashes unless an ordering is already available. Over a
  scan of a stored table the planner now compares both ways as PostgreSQL does (`cost_agg`, `add_path`):
  sorting wins when its costs are within 1% of hashing, which happens for few input rows. Any other input
  is still hashed, because its costs do not follow PostgreSQL's.
* With `PlanOptions::verbose` the target list also carries the keys of every window as resjunk columns, and
  the nodes below the projection that drops resjunk columns list them in `Output`.
* Unchanged: an index that bounds a scan wins over a sequential scan (`plan-scan-costs.md`), and
  `PlanContext::table_rows` stays empty (`pgarbor-plan-01-row-count-hints.md`, deferred).
