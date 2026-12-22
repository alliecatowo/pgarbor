# Attaching partitions and partition indexes

- `IndexSpec::only`: `CREATE INDEX ... ON ONLY` leaves a partitioned table's partitions alone; the
  index is invalid until every partition has an index attached.
- `AlterTableCmd::AttachPartition { child, of }` and `AlterTableCmd::AttachIndexPartition { index }`.
- `CatalogTxn::attach_partition` and `CatalogTxn::attach_index_partition`.
- Attaching to a partitioned table that has or is referenced by foreign keys is 0A000 (SQL-14).
