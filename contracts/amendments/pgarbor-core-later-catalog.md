# pgarbor-core: the catalog of a transaction that keeps its snapshot

`TxnSnapshot` gains `later: Option<Arc<LaterCatalog>>`. A REPEATABLE READ or SERIALIZABLE transaction reads
rows as of its snapshot, and the keys of the catalog and sequence spaces as of the start of the statement
(`Txn::begin_statement` renews `later`). `later` is `None` while nobody committed since the snapshot.

- `Txn::note_storage_change(relation, StorageChange)`: TRUNCATE and ALTER TABLE rewrites leave a relation empty
  for older snapshots, REFRESH MATERIALIZED VIEW shows them the new rows. The engine keeps the committed
  changes in memory while a transaction with an older snapshot runs; the file format does not change.
- `Txn::catalog_matches_head(keys)`: whether the statement's catalog and storage changes are still current.
- `Txn::snapshot_with_catalog()`: the snapshot with the catalog as of the snapshot, for catalog tables that
  are read as tables, and to find indexes made after it (`CatalogEnv::index_covers_snapshot`).
- `catalog_retry` restarts a statement at every isolation level.
