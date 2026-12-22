# plan / exec: sort methods, hash tables and kept rows in EXPLAIN ANALYZE

* `ScanCounters` has `sort`, `hash_table`, `storage` and `removed_by_join_filter`. They show as `Sort Method`, the
  `Buckets` line of the `Hash` node, `Storage` and `Rows Removed by Join Filter`.
* Like the memory of hashed grouping, these are computed: what PostgreSQL's `tuplesort.c`, `nodeHash.c` and `tuplestore.c`
  take for the same rows with the same `work_mem` (`sort_space`, `hash_join_space`, `store_space`). A sort can thus be
  reported as an external merge although PGArbor sorts in memory. A sort whose merge passes are written takes the rows of
  each run to be spread evenly. A node with a row whose size is not known (an anonymous record) shows no line.
* `ActualStats::nodes` holds totals. The rendering divides rows and times by the loops. It also covers sub-plans, CTEs and
  `Recursive Union`, which has an index of its own before those of its two inputs. A node takes rows and loops from the
  `Project` and `Filter` nodes above it, which are not shown.
* `RowSource::set_tuple_bound` (PG `ExecSetTupleBound`): `Limit` tells the sort below how many rows it needs, also for a
  limit that is not a constant.
* `Executor::epoch` names a parameter frame. `with_outer` makes a new one and restores the old one behind it, and the inner
  side of a nested loop without parameters keeps that of the join. So `Materialize`, `Sort` and `HashJoin` there are filled
  once.
* The query of a CTE is run row by row as its scans ask for them, with an epoch of its own.
* `HashJoin` looks for an outer row first, as `ExecHashJoinImpl` does, and does not read the outer side of an empty table.
* None of these figures is measured. `Sort Method`, the `Hash` node's buckets, batches and memory, `Storage` and the
  memory of `HashAggregate` are modelled from the rows. PGArbor sorts, hashes and stores in memory and writes nothing to
  disk for them: a `Disk` figure (or `external merge`, or more than one batch) is what PostgreSQL would have written, not
  space PGArbor used.
