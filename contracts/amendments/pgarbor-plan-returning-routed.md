# pgarbor-plan: `ModifyTableNode::returning_routed_system`

A new flag, set for INSERT and MERGE into a partitioned table whose RETURNING reads `xmin`, `xmax`, `cmin`
or `cmax` of the inserted row. The executor raises PostgreSQL's "cannot retrieve a system column in this
context" (0A000) for the first such row it would return.
