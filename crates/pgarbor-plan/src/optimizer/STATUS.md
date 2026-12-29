# Port of PostgreSQL 18.7's path planner: state

Compiles and passes `234/235` regress and `130/130` isolation.

## Ported (C file: functions)
- `pathnode.rs`: `add_path`, `add_path_precheck`, `add_partial_path`, `set_cheapest`, cost comparisons, and `create_*_path` for append, merge append, material, memoize, unique, gather, gather merge, sort, incremental sort, and the three joins.
- `costsize.rs`: gather, sort, append, material, memoize, the three joins (initial and final), parallel divisor, and join rel sizes.
- `allpaths.rs`: base and append rel sizes and paths, ordered and parallel append, gather paths, `standard_join_search`, and partitionwise join paths.
- `indxpath.rs`: `consider_index_join_clauses`, `get_loop_count`, and index path costing; index matching remains in `index.rs`.
- `joinpath.rs`, `joinrels.rs`, `relnode.rs`, `pathkeys.rs`: join paths, join rels, rel nodes, and pathkeys.
- `analyzejoins.rs`: `reduce_unique_semijoins`.
- `createplan.rs`: scans, joins (including `RightSemi`/`RightAnti` and parallel hash join), append, sort, unique, gather, material, memoize, and partition pruning.
- `planner.rs`: `init_parallel_mode_ok`, `apply_scanjoin_target_to_paths`, `create_ordered_paths`, `create_partial_grouping_paths`, `create_distinct_paths`, `create_window_paths`, and `create_limit_path`.
- `prepunion.rs`: set-op (`UNION`/`INTERSECT`/`EXCEPT`) path planning.
- `equivclass.rs`, `initsplan.rs`, `clausesel.rs`, `placeholder.rs`, `prepjointree.rs`, `relids.rs`: ported/adapted from the earlier planner code.

## Integration
- `upper::rows` asks `partitionwise::paths`, then `optimizer::paths`; `None` falls back to the older planner code for unhandled shapes.
- `parallel_mode_ok` is gated in `planner::init_parallel_mode_ok` and passed into `optimizer::paths`; `parallel.rs` still handles remaining fallback shapes.
- `RightSemi`/`RightAnti` joins and shared parallel hash tables (`SharedHashTable` / `HashJoinNode::parallel`) are wired through `pgarbor-plan` and `pgarbor-exec`.
