# pgarbor-plan / pgarbor-exec: partial aggregation over partitions

`AggSplit::Partial` and `AggSplit::Final` are used without a `Gather` too: the input of the final step can be an `Append`
(with or without merge keys) whose children are partial aggregates, one per partition (`partition_agg.rs`).

* `RowSource::take_partial` of an `Append` and a `Merge Append` hands on the states of all children. The final step
  orders the groups by the merge keys of the `Append`, as it does with those of a `Gather`.
* `setrefs::finalize` resolves the keys and calls of such a final step as those of its first part; `narrow` keeps all
  columns below it.
