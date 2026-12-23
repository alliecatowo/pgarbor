# pgarbor-plan: run-time partition pruning

- `AppendNode` has `prune` (`partprune::PruneTree`: the steps of each partitioned level and which child reads each
  partition) and `removed` (children left out when the plan started, EXPLAIN `Subplans Removed`).
- `PlanOptions::start_params` gives the values of a generic plan that is explained.
- `prune_at_start` and `support_call` are public for the executor, which runs the start steps before it builds the
  operators and the scan steps at every start of the `Append`.
- `inherit::plan_inherited_scan` takes the repeat count of a look-up, so that members use their indexes for the values
  of an outer row.
