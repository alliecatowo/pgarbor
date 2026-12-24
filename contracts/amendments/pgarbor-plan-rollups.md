# pgarbor-plan: grouping sets are planned as rollups

`AggregateNode` gets `rollups: Vec<Rollup>`, and `Rollup { hashed, sets, keys }` is new. With grouping sets over keys,
`grouping_sets` lists the sets rollup by rollup, the longest first within a sorted one, and the members of each set in the
order of the rollup's keys. The node is `Sorted` if no rollup is hashed, else `Hashed` (`MixedAggregate` if both kinds
occur). The executor groups the first sorted rollup as the rows come, sorts the rows again for each further one, and
returns the hashed groups last (PostgreSQL `AGG_SORTED`, `AGG_MIXED`, `AGG_HASHED`).
