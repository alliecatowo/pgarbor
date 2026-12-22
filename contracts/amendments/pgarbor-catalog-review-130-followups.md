# pgarbor-catalog: review-130 follow-ups

- `Role::database_config` (serde default) stores `ALTER ROLE ... IN DATABASE` settings; new
  `CatalogTxn::set_role_database_config` and `edit_role_config`. `set_role_config` is unchanged.
- `CatalogTxn::set_index_valid`: CREATE INDEX CONCURRENTLY commits the index invalid, then builds it.
- Partitions hold foreign key rows with `Constraint::parent` set. The executor enforces through the
  topmost constraint and skips derived rows.
- `FollowUp::CheckPartitionRemoval` checks references on DETACH PARTITION.
