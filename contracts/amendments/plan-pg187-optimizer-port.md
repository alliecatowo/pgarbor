# Plan: PostgreSQL 18.7 optimizer upper pathification port (RFC 001)

Status: active (Wave 2, unit `2A-planner-upper`).

## Provenance

This amendment records the provenance of the PostgreSQL 18.7 optimizer upper pathification port in
`crates/pgarbor-plan/src/optimizer/` (under the PostgreSQL License, see `THIRD_PARTY_NOTICES.md`),
continuing the RFC 001 planner port:

- `crates/pgarbor-plan/src/optimizer/planner.rs` — ported from PostgreSQL 18.7
  `src/backend/optimizer/plan/planner.c`:
  - `standard_planner` parallel-mode preconditions (`parallel_mode_ok_for_plan`)
  - `apply_scanjoin_target_to_paths`
  - `make_sort_input_target`
  - `can_partial_agg`
  - `make_ordered_path`
  - `gather_grouping_paths`
  - `create_partial_grouping_paths`
  - `create_grouping_paths` (`make_grouping_rel`, `is_degenerate_grouping`,
    `create_degenerate_grouping_paths`, `create_ordinary_grouping_paths`,
    `add_paths_to_grouping_rel`)
  - `create_distinct_paths` (`create_partial_distinct_paths`, `create_final_distinct_paths`)
  - `create_window_paths` (`create_one_window_path`)
  - `create_ordered_paths`
  - `create_limit_path`
- `crates/pgarbor-plan/src/optimizer/costsize.rs` — ported from PostgreSQL 18.7
  `src/backend/optimizer/path/costsize.c`:
  - `cost_agg` (with spill costing and `HAVING` selectivity)
  - `get_windowclause_startup_tuples`
  - `cost_windowagg`
  - `cost_group`
- `crates/pgarbor-plan/src/optimizer/createplan.rs` — upper plan creation helpers ported from
  PostgreSQL 18.7 `src/backend/optimizer/plan/createplan.c`:
  - `create_group_plan`
  - `create_upper_unique_plan`
  - `create_agg_plan`
  - `create_windowagg_plan`
  - `create_limit_plan`
  - deferred `Gather` / `Gather Merge` marker helpers coordinated with `parallel::parallelize`
- `crates/pgarbor-plan/src/partition_agg.rs` — aligned `appended` CPU multiplier with PostgreSQL
  18.7 `cost_append` (`APPEND_CPU_COST_MULTIPLIER = 0.5`).

## Parallel-safety verification and gating

Before enabling `PlannerState::parallel_mode_ok`, `crates/pgarbor-exec/src/node_gather.rs` and
`crates/pgarbor-exec/src/node_hashjoin.rs` (plus `node_agg.rs` and `node_scan.rs`) were audited:

1. **Verified parallel-safe and enabled in `optimizer/planner.rs`**:
   - Sequential scans (`SeqScan`) without `tid`/`tablesample` — shared via `SharedScan` mutex batch
     cursor (`node_scan.rs:662`).
   - B-tree index scans (`IndexScan`) without `MethodSearch` — shared via `Claim` atomic batch
     numbering (`node_scan.rs:1262`, `index.rs:1883` sets `shared: Some` only for b-tree).
   - Cooperative parallel hash join (`HashJoin` with `parallel = true`) — all participants enter
     `SharedHashTable::build_and_sync` unconditionally (even when their share of outer rows is empty),
     merge disjoint `local_rows` from `driving_scans` into a single `SharedBuilt`, synchronize at
     `finish_probe` so exactly one participant emits unmatched tail rows for `Right`/`Full`/
     `RightAnti`, and use atomic `swap(true, AcqRel)` in `mark_matched` for `RightSemi`.
     `joinpath.rs` further restricts `shares_hash_table` to `Inner | Left | Semi | Anti` and excludes
     `Full | Right | RightAnti | RightSemi` from non-shared worker hash joins.
   - `NestedLoop` and `MergeJoin` with partial outer (`Inner | Left | Semi | Anti`) and
     parallel-safe inner.
   - Parallel `Append` (including mixed partial and non-partial driving scans).
   - `Gather Merge` over `Sort` (`Sort.keys` finalized by `setrefs::finalize`).
   - Two-phase partial aggregation (`AggSplit::Partial` directly beneath `Gather` / `Gather Merge`,
     with `AggSplit::Final` above) for combinable built-in non-`DISTINCT`, non-ordered, non-direct-arg
     aggregates without grouping sets or correlated sub-plans.

2. **Kept gated off (not emitted as partial paths by `optimizer/planner.rs`)**:
   - `Sort` directly between `Gather Merge` and `Aggregate(Partial)`: `Sort` does not implement
     `RowSource::take_partial` in `pgarbor-exec`; `Gather Merge` over `Partial GroupAggregate`
     keeps `Sort` below `Aggregate(Partial)`.
   - `Distinct` partial paths: `PlanNode::driving_scans` in `plan.rs` and `parallel_hash_joins` in
     `node_gather.rs` do not descend into `NodeKind::Distinct` or `NodeKind::Limit`, so workers would
     scan the entire input rather than sharing it. `parallel.rs` fallback remains active for unhandled
     shapes.
   - Bare `Gather Merge` over non-`Sort` subtrees (e.g., bare `IndexScan`, `MergeJoin`,
     `MergeAppend`): `setrefs.rs:478` skips `GatherNode::merge`, so deferred `Gather Merge` reads
     finalized `Sort.keys` (or `final_agg.group_keys` for partial grouped aggregates) to avoid
     slot-renumbering mismatches from `narrow.rs`.
   - DML (`ModifyTable`), `LockRows`, modifying/present CTEs, scrollable cursors,
     `max_parallel_workers_per_gather == 0`, and queries containing parallel-unsafe (`'u'`) functions.

## Deferred `Gather` materialization and `parallel.rs` fallback

`crates/pgarbor-plan/src/narrow.rs:253` rejects `NodeKind::Gather` before `parallel::parallelize`,
and `crates/pgarbor-plan/src/setrefs.rs:478` does not rewrite expressions in `GatherNode::merge`.
Until a later wave updates `narrow.rs`, `setrefs.rs`, and `planner.rs` to allow early `Gather`
construction, `optimizer/createplan.rs` attaches internal marker `Prop` entries that
`parallel::parallelize` unconditionally strips (and materializes into `Gather` / `Gather Merge`
nodes after `setrefs::finalize` when all statement-level safety checks pass).

Subtrees already planned with `optimizer/planner.rs` partial/gather decisions skip the redundant
post-hoc `descend()` rewrite in `parallel.rs`. Shapes not yet handled by `optimizer/planner.rs`
(legacy `join.rs` fallbacks, `DISTINCT`, `debug_parallel_query`) keep the existing `parallel.rs`
fallback unchanged.
