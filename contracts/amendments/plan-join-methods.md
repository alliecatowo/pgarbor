# Joins are chosen by cost, and `Memoize`

* `plan_join` compares hash joins, merge joins, nested loops and index look-ups, with either input as the outer one, by
  PostgreSQL's costs. Join sizes and group counts use the statistics of the columns (`join_size`).
* New node `NodeKind::Memoize(MemoizeNode { input, keys, binary })`, only as the inner side of a nested loop: it keeps the
  rows its input returned for the values of `keys` (`OuterRef`s of that loop), up to `work_mem * hash_mem_multiplier`.
  `binary` is `Cache Mode: binary`. `ScanCounters::cache` has its counters for EXPLAIN ANALYZE.
* `PlanOptions` has `enable_memoize` and `hash_mem`.
* `AggregateNode::expected_groups` has the groups expected for each grouping set, by which hash tables are sized.
* A `HashJoin` claims no `ordering`.
* `EXISTS`, `NOT EXISTS` and `op ANY` conditions of `WHERE` on simple sub-queries become `Semi` and `Anti` joins before
  the logical plan is built (`semijoin`): the range entries of the sub-query go behind those of the query. Such a join has
  the slots of its left side only.
* `inner_unique` of the join nodes is true if an outer row has at most one partner by a unique index (`Inner Unique`).
