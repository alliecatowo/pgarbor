# pgarbor-exec: triggers on indirect writes

- `TableDesc` gains `stored_generated: Vec<(i16, BoundExpr)>`, so writers that have no planner spec
  (ON CONFLICT DO UPDATE, foreign-key actions, BEFORE ROW triggers) can recompute generated columns.
- `dml_update::apply_update` returns `Result<Option<Vec<Datum>>>`; `None` means a BEFORE UPDATE
  trigger skipped the row. It now fires those triggers instead of rejecting the table.
