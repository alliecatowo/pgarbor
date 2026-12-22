# IndexSpec.only and partitioned index attach

- `IndexSpec` gains `only: bool` (`CREATE INDEX .. ON ONLY`): a partitioned table's index is left
  uncreated on its partitions, and invalid while it has any.
- `CatalogTxn::attach_partition_index(parent, child)` and `AlterAction::AttachIndexPartition`
  implement `ALTER INDEX .. ATTACH PARTITION`; the index turns valid once every partition has one.
