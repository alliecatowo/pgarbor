# pgarbor-plan, pgarbor-exec: WITH queries that read outer columns

A materialized WITH query is planned into `Plan::ctes`, outside the tree of the query level that owns the WITH list. The
columns it reads from the levels around that one had no way in, and it was run once for the whole statement.

- `NodeKind::BindCtes(BindCtesNode { input, binds, ctes, subplans })` is the top of a level with such WITH queries
  (`LogicalNode::BindCtes` before physical planning). `binds` gives each of them its outer columns, which its body reads as
  `OuterRef { levels_up: 0, index }`. `ctes` and `subplans` are what depends on those values. EXPLAIN hides the node.
- When the level is started with new values, the node sets `CteRt::params`, marks the listed CTEs to be run again
  (`CteRt::restart`) and clears the caches of the listed sub-plans. An uncorrelated WITH query is still run once.
- `PlannerState::levels_below` counts from the nearest level around both, because a WITH query put in the place of its
  reader is beside the query with the WITH clause, not below it.
- Sub-links are converted in aggregate and window calls, grouping, partition and sort keys and frame offsets.
  `subplan::process_sublinks_over` leaves what the input has computed as it was written, which is how it is found there.
