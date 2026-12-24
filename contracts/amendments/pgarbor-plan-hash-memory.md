# plan / exec: memory of hashed grouping in EXPLAIN ANALYZE

* `ScanCounters::hash_kilobytes` is new. HashAggregate, also for DISTINCT, shows `Batches: 1  Memory Usage: NkB`, in the
  other formats `HashAgg Batches`, `Peak Memory Usage`, `Disk Usage` and, with COSTS, `Planned Partitions`.
* The size is computed, not measured: what PostgreSQL's hash table and memory contexts take for the same groups
  (`pgarbor_exec::hash_memory`), like the page counts of its heap layout. The number of batches is PGArbor's own, always
  one, also where PostgreSQL would write to disk.
* Transition values outside of the group's tuple are followed row by row in a model of PostgreSQL's allocation sets
  (`memory_model::AllocSet`): fixed-size states, copied values (`max(text)`), `numeric` sums, `array_agg` and `string_agg`.
  Grouping sets have a table each. An aggregate with another internal state (JSON, XML, ranges) shows no line.
* Grouping sets with the empty set and hash tables are a `MixedAggregate`, with `Group Key: ()` after the hash keys.
* An aggregate with HAVING reports the groups it removed.
* It models PostgreSQL's memory for `EXPLAIN` and says nothing about PGArbor's own. The first size of the table comes
  from the planner's estimate of the groups, which does not use column statistics, so after `ANALYZE` the figure can
  differ from PostgreSQL's (`cost::estimate_distinct` for DISTINCT).
