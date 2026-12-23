# plan / exec: memory of hashed grouping in EXPLAIN ANALYZE

* `ScanCounters::hash_kilobytes` is new. HashAggregate, also for DISTINCT, shows `Batches: 1  Memory Usage: NkB`, in the
  other formats `HashAgg Batches`, `Peak Memory Usage`, `Disk Usage` and, with COSTS, `Planned Partitions`.
* The size is computed, not measured: what PostgreSQL's hash table and memory contexts take for the same groups
  (`pgarbor_exec::hash_memory`), like the page counts of its heap layout. The number of batches is PGArbor's own, always
  one, also where PostgreSQL would write to disk.
* Grouping sets and aggregates whose state has no size known here show no line.
* An aggregate with HAVING reports the groups it removed.
* It models PostgreSQL's memory for `EXPLAIN` and says nothing about PGArbor's own. The first size of the table comes
  from the planner's estimate of the groups, which does not use column statistics, so after `ANALYZE` the figure can
  differ from PostgreSQL's (`cost::estimate_distinct` for DISTINCT).
