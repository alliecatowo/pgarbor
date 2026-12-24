# pgarbor-plan: window run conditions and incremental sort

- `WindowAggNode` gains `run_condition`, `filter` and `top` (PG `WindowAgg.runCondition`, `plan.qual`,
  `topWindow`); `LogicalWindow` gains `run_condition` and `top`. The executor stops computing a partition at
  the first row that fails the run condition.
- `SortNode` gains `presorted`: the number of leading keys the input is sorted by. Above 0 the node sorts one
  run of equal leading values at a time (PG Incremental Sort). Set between and above windows only.
- `PlanOptions` gains `enable_incremental_sort`.
