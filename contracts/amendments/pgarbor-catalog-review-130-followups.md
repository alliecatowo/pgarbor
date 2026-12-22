# pgarbor-catalog: review-130 follow-ups

- `CatalogTxn::set_index_valid`: CREATE INDEX CONCURRENTLY commits the index invalid, then builds it.
- Partitions hold foreign key rows with `Constraint::parent` set. The executor enforces through the
  topmost constraint and skips derived rows.
- `FollowUp::CheckPartitionRemoval` checks references on DETACH PARTITION.
