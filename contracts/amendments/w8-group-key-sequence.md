# `AggregateNode::key_order`

`pgarbor_plan::plan::AggregateNode` has a new field `key_order: Vec<usize>`: the positions in `group_keys` in the
sequence in which the planner takes the keys (PostgreSQL's reordered group pathkeys). EXPLAIN prints `Group Key` in
that sequence. `group_keys` and the node's output columns are unchanged, so executors ignore the field. Empty means the
stored sequence.
