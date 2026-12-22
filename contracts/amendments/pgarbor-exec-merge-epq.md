# pgarbor-plan/pgarbor-exec amendment: MERGE EvalPlanQual under READ COMMITTED

- `plan.rs` `MergeSpec` gains `on_condition: Option<BoundExpr>`: the join condition over the INPUT row
  (planned like the WHEN conditions). Set by `build_merge`.
- `modify.rs` `run_merge` locks each target row it acts on. A row deleted by a concurrent transaction is
  re-classified as NOT MATCHED BY TARGET for its source row (PG `TM_Deleted`). A row updated by a
  concurrent transaction is re-joined: `on_condition` is re-checked on the latest image, and when it still
  holds the WHEN clauses are evaluated again over the latest image; when it no longer holds, the source row
  takes no action. Under REPEATABLE READ / SERIALIZABLE the 40001 errors stay as before.
