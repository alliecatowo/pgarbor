# pgarbor-plan: plans are chosen from paths

Status: built, except for what the last section names. Sources: PostgreSQL 18.6 `allpaths.c`, `joinpath.c`, `pathkeys.c`,
`costsize.c`, `planner.c`, `prepunion.c`, `pathnode.c`.

## The rule

Each step of a query offers every way to compute its rows that could be the best one for the steps above it. Nothing is
built until the top step has chosen. What is chosen is what runs, and EXPLAIN prints the tree that runs. No step looks at
the shape of the query to prefer a plan: only cost, order and the share of the rows that is read count.

## Path (`paths.rs`)

| Field | Meaning |
|---|---|
| `disabled` | number of steps that an `enable_*` setting forbids; compared before the cost |
| `cost` | `startup` until the first row, `total` until the last one |
| `rows`, `width` | the same estimate for all paths of one relation |
| `order` | sort keys (PostgreSQL pathkeys), in the terms of the output columns of the step (`PlanNode::vars`) |
| `level` | the query level, for the node that is built |
| `parts` | the inputs of an Append, so that an Append above can take them over |
| `make` | builds the `PlanNode`; called once, for the chosen path |

`Rel` holds the paths of one relation. `Rel::add` follows `add_path`: a path is dropped if another one is no worse in
`disabled`, cost (1 % fuzz) and order. Startup cost counts only if `first_rows` is set (`consider_startup`), which a `Goal`
with a fraction does. `cheapest`, `quickest`, `cheapest_part(fraction)` and `sorted(keys)` are `set_cheapest`,
`cheapest_startup_path`, `get_cheapest_fractional_path` and `get_cheapest_path_for_pathkeys`.

## Goal: what the step above asks for

| Field | PostgreSQL |
|---|---|
| `order`, `any_sequence` | `query_pathkeys`; for grouping and DISTINCT the keys may come in any sequence |
| `order_by` | the ORDER BY that follows, to sort groups for it |
| `fraction` | `tuple_fraction`: 0 = all rows, below 1 = share, from 1 on = a number of rows |
| `kept` | `limit_tuples`, for a bounded sort |
| `loops` | the relation is read again for each outer row: `loop_count` of a parameterized path |
| `every_order` | keep all sorted paths, for a join above |

A goal is a wish. The paths that come back may have less order, and the caller adds what is missing: nothing, an
incremental sort (`presorted > 0`) or a full sort (`upper::sort_path`).

## Equal values (`wanted::Equal`)

Conditions `a = b` and `a = constant` that hold in all rows of a relation make sort keys redundant. `Equal::needed` drops
such keys, `presorted` counts the leading keys that an order gives, `useful` cuts an order to what the goal can use.
`constants` says whether an expression without columns has one value in all rows: not so in set operations and grouping sets.
Joins use the full equivalence classes in `joins/classes.rs`, with one member per relation and nullable sides kept apart.

## Steps (`upper::paths`)

| Step | Module | Paths |
|---|---|---|
| FROM | `joins`, `upper::rows` | all top paths of the join search, or of the only table |
| tree of tables, UNION ALL | `append` | Append of the cheapest inputs, Append of the quickest, Merge Append per wanted order |
| Filter, Project, LockRows | `planner` | one per input path; order translated through the output columns |
| Aggregate | `agg::aggregate_paths` | hashed; sorted, on every useful input order, with full or incremental sort |
| Window | `window::window_paths` | one per input path, sorted for each window |
| Distinct | `sort_limit::distinct_paths` | hashed, or Unique over a sorted input; `DISTINCT ON` only sorted |
| UNION, INTERSECT, EXCEPT | `setop`, `sort_limit::union_paths` | hashed, or sorted inputs (`SetOp`, `Unique` over Merge Append) |
| Sort | `upper::ordered` | paths that have the order, incremental and full sorts of the others |
| Limit | `sort_limit::limit_paths` | one per input path, costed for the part that is read |

## Append relations (`append.rs`)

An inheritance or partition tree and a UNION ALL are the same thing: inputs with one output row shape (`Shape`). Input
orders are in the terms of the parent. Nested Appends without an order of their own become one. In a join such a relation
offers its ordered paths for the join keys and the ORDER BY, and paths that search each input for the values of outer
rows. The latter are kept only if an input really uses these values.

Conditions on a sub-select move into every input of a set operation except `EXCEPT` (`goes_into`): not with volatile
functions, sub-selects, set-returning functions, a security barrier that they could leak through, inputs of differing
types, or columns that `DISTINCT ON` or a window does not group by.

A condition moves below a grouping step (DISTINCT, INTERSECT, UNION, a window's PARTITION BY, GROUP BY) only if it cannot tell
apart values that the step takes as equal (`same_value.rs`, PostgreSQL `expression_has_grouping_conflict`).

## Outer joins and filters

`Problem::fixed` names the outer joins below a condition that reads the columns they make NULL. A higher join that has them
on its nullable side keeps its place above that condition: moved below it, rows that it must keep would be filtered.

## Changed CONTRACT types

`SortNode.presorted` (leading keys the input has: an incremental sort), `AppendNode.merge` (keys to merge by: a Merge
Append), `SetOpNode.sorted`, `ValuesScan.alias`, `PropValue::Group`, `ScanCounters.incremental`. The executor has a node for
each: `node_incremental_sort.rs`, `node_merge_append.rs`, `node_setops.rs`.

## What comes next, and where

* Partitionwise joins and grouping: `append::paths` takes any inputs with their own `Rel`. Give it one `Rel` per pair of
  partitions, or per partition to group, and add the result to the `Rel` of the join or the aggregate.
* Parallel plans: `parallel.rs` adds `Gather` and `Gather Merge` to the plan that the paths chose, where its own costs
  say they are cheaper. Join methods and access paths are still chosen as for one process. To choose them for parallel
  plans too, add a second list of partial paths to `Rel`, with a worker count in `Path`, and turn them into ordinary
  paths with `Gather` in `upper::rows` and in each upper step.
* MIN and MAX by index: one more path in `agg::aggregate_paths`: for each aggregate a `Goal { order, fraction: 1.0 }` on
  the input with `IS NOT NULL` added, as an init plan (`planagg.c`).
* Grouping: `GROUP BY` keys in the sequence of an input order are found through `Goal.any_sequence`; the input of ordered
  aggregates is not presorted yet.
* Incremental sort below a merge join: `joins/make.rs` sorts fully.
