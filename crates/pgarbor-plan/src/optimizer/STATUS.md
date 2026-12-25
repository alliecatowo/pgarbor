# Port of PostgreSQL 18.7's path planner: state

Does not compile. Nothing here has been run: no test, no plan compared. Do not land.

## Ported (C file: functions)
- pathnode.c: add_path, add_path_precheck, add_partial_path, set_cheapest, the cost comparisons, create_*_path for append, merge append, material, memoize, unique, gather, gather merge, sort, incremental sort and the three joins.
- costsize.c: gather, sort, append, material, memoize, the three joins (initial and final), parallel divisor, join rel sizes. Scan costs stay in `scan_cost.rs`; no agg or window costs.
- allpaths.c: base and append rel sizes and paths, ordered and parallel append, gather paths, standard_join_search, partitionwise join paths.
- indxpath.c: only consider_index_join_clauses, get_loop_count and the like. What an index matches stays in `index.rs`.
- joinpath.c, joinrels.c, relnode.c, pathkeys.c: whole, for what FROM needs. analyzejoins.c: reduce_unique_semijoins.
- createplan.c: scans, joins, append, sort, unique, gather, material, memoize, partition pruning. No upper nodes.

## Moved old code with small changes
equivclass.rs, initsplan.rs, clausesel.rs, placeholder.rs, prepjointree.rs, relids.rs; `Problem::sort_key` in createplan.rs.

## Does not compile
`q cargo check -p pgarbor-plan` gives 30 errors; the borrow checker has not run yet, so expect more.
- `plan::JoinType::{RightSemi, RightAnti}` are missing in matches: cost, explain, explain_fmt, join_size, partitionwise, pushdown, initsplan (`kind_of`).
- prepjointree.rs: import `initsplan::Kind`. pathkeys.rs: import `pgarbor_catalog::index_am`.
- `LogicalNode::Scan` holds a Box: allpaths:191, indxpath:121, joinpath:660. `NodeKind::Append` holds none: createplan:310.
- createplan:519: `is_outer` is `is_outer_join`. indxpath:433: take `CPU_OPERATOR_COST` from `cost`. join.rs:945: set `parallel: false`.
- pgarbor-exec has not been checked since JoinType and HashJoinNode changed.

## Missing behavior
- Executor: right semi and right anti in the hash join, right anti in the merge join, and a hash table that workers fill together (`HashJoinNode::parallel`). `driving_scans` already lists the inner scans of such a join, so node_gather.rs would share them out while each worker has a table of its own: WRONG ROWS until that is written.
- EXPLAIN: `Parallel Hash`, and `Workers Planned` for a Gather that createplan makes (only `parallel.rs::gather` sets it).
- `PlannerState::parallel_mode_ok` is never set, so no partial path is made. `paths::Rel::partial` is filled but nothing reads it.
- planner.c (upper half) and prepunion.c: nothing is ported or read.

## Next
1. The errors above, then the executor joins. 2. planner.rs: apply_scanjoin_target_to_paths first (project `paths` and `partial`, then gather), then create_ordered_paths, create_partial_grouping_paths, create_grouping_paths, distinct, window, limit. 3. Set `parallel_mode_ok` from the preconditions in `parallel.rs::parallelize`.

## The switch
`upper::rows` asks `partitionwise::paths`, then `optimizer::paths`; `None` means the older code below it plans the shape. The old join search is gone from this branch: it is `crates/pgarbor-plan/src/joins/` in commit 858ae42f6. While `parallel_mode_ok` is false, the pass in `parallel.rs` still adds Gathers after planning. Remove it, partitionwise.rs and partition_agg.rs only when the upper half uses partial paths.
