# Gating filters

`FilterNode` has a `gate` flag: the predicate reads no row of its level and is not volatile. The executor asks it once
per scan before it reads the input, and EXPLAIN shows the node as a `Result` with a `One-Time Filter`
(PG `create_gating_plan`). Its cost is that of its input.
