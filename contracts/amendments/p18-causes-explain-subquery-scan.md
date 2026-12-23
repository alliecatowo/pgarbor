# pgarbor-plan: what EXPLAIN needs to know about a projection

- `ProjectNode` has `scan: Option<Box<SubqueryScan>>`, set on the boundary of a sub-select in FROM, and
  `shown: Option<ShownProject>`, how EXPLAIN shows it. `ProjectNode::new` leaves both unset.
- `PlanNode::vars_level` names the query level of the range table behind `vars`.
