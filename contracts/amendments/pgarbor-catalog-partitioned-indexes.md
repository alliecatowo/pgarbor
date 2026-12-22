# pgarbor-catalog: partitioned indexes

- `model::Index` gains `parent: Oid` (`#[serde(default)]`, 0 = none): the partitioned index this
  index is a partition of. It is listed in `pg_inherits` and carries PartitionPri / PartitionSec
  dependencies, as does the matching constraint (`Constraint::parent`).
- An index on a partitioned table has relkind `I`, no storage and no `BuildIndex` follow-up;
  `create_index` and PRIMARY KEY / UNIQUE constraints recurse into the partitions.
