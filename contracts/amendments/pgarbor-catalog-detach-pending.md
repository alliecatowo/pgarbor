# pgarbor-catalog: a partition whose detach is pending

* `Relation::detach_pending` (`pg_inherits.inhdetachpending`) is set by the first transaction of `DETACH PARTITION
  ... CONCURRENTLY` and cleared when the detach is completed. `partition_of` stays until then, so the bound still
  holds for the partition and against new ones.
* `CatalogSnapshot::inheritance_children`, `ordered_children`, `partition_children`, `inheritance_tree` and
  `partition::partitions_of` leave such a partition out. `ordered_partitions` and `partition::all_partitions_of`
  do not.
* `CatalogSnapshot::as_read_from(then)` gives the catalog to a transaction that keeps an older data snapshot: a
  partition whose detach was not pending `then` is still in those lists. `invalidation::diff` reports the partitions
  two snapshots differ in this way.
* `CatalogTxn::detach_partition_concurrently` marks, `finalize_detach_partition` completes, and
  `require_no_pending_detach` refuses other ALTER TABLE commands on the partition.
