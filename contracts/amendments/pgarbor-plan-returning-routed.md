# pgarbor-plan: `ModifyTableNode::returning_routed_system`

A new flag, set when the target is partitioned and RETURNING reads `xmin`, `xmax`, `cmin` or `cmax` of the
new row. The executor raises PostgreSQL's "cannot retrieve a system column in this context" (0A000) for a
row that INSERT or MERGE routes to a partition with the parent's column layout, and for a row that UPDATE
moves from a partition with another layout to one with the parent's.
