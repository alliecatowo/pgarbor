# Partitions without matching rows are not scanned

* `plan_inherited_scan` leaves out the members whose partition bound contradicts the conditions that compare key columns
  with constants (`prune`). If none is left, or a condition is false, the scan is a `Result` with `One-Time Filter: false`.
  Conditions on parameters and on values known at run time do not prune.
* Members are read in the order of their bounds, each partitioned table with all below it. `TableRef::alias` of a member
  is that of the parent, numbered if there are several or if the statement changes them.
* `FunctionScan::alias` and `FunctionScan::schema` name the function scan in EXPLAIN.
* `LockRows` finds the member a row came from in its row identity, as `ModifyTable` does.
