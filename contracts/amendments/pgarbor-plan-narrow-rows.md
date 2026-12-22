# Rows are cut down to the columns read above them

* `narrow::cut_plan` runs between planning and `setrefs::finalize`. `needed` of the table scans is now computed: a column
  that neither the scan's conditions nor a node above reads is not decoded and stays NULL.
* The input of `Sort`, `Materialize`, `WindowAgg` and the inner side of a `HashJoin` has only the slots read above it, by a
  `Project` that EXPLAIN does not show. So has a join below another node than a projection. `Estimate::width` is that of
  the columns read, by the column statistics if there are any.
* A sub-query computes NULL for an output the query around it does not read, unless it is volatile, returns a set or is
  sorted or grouped by (PG `remove_unused_subquery_outputs`).
* `LogicalScan::reads.above` and `LogicalJoin::above` name the columns read above a scan or join.
* An `Aggregate` with grouping sets has a term in `vars` for the mask slot, so that `vars` and `out` of all nodes are
  parallel.
