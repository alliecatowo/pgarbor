# Nested loops with a look-up are chosen by cost

`index::find_param_index` and the rules on the number of rows are gone. `plan_join` plans the look-ups in each side that
may be the inner one with `Wanted::loops`, the number of outer rows, and compares their cost with that of the hash, merge or
plain nested loop join (`join_cost`). An `enable_*` parameter that is off counts before the cost, as in PostgreSQL.

The inner scan checks every join condition it can. `NestedLoopNode::qual` has only the others, and no longer repeats the
equalities that the index answers.

`LogicalScan` has a new field `policies`: the row security conditions with their security levels (`qual_order`).
