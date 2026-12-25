# Common, storage, core, exec: reverse KV scan (`KvRead::scan_rev`)

Extends ARCH-06 (`KvRead`), STORE-06 (`btree::read`), and TXN-03 (`overlay` / `TxnKv`) so backward
index scans (`ORDER BY ... DESC LIMIT 1`, `max(id)`, backward cursors) walk keys lazily in
descending bytewise order instead of materializing and reversing the entire forward scan.

- `pgarbor_common::KvRead` gains:
  - `fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>>`
    with a default fallback that collects `self.scan(lower, upper)?` and reverses it so minor/test
    implementations keep compiling.
  - `fn scan_prefix_rev<'a>(&'a self, prefix: &[u8]) -> Result<KvIter<'a>>` mirroring `scan_prefix`.
  - `MemKv` overrides `scan_rev` with lazy `BTreeMap::range(...).rev()` and an empty-range guard.
- `pgarbor_storage::btree::read::RevIter` implements lazy O(height) positioning and stepping in
  descending bytewise order, respecting `Included`, `Excluded`, and `Unbounded` bounds, empty trees,
  empty/inverted ranges, stale separators, overflow values, and `advance_loading`.
- `pgarbor_core::overlay::merge_scan_rev` merges a descending base iterator with
  `Overlay::map.range(...).rev()`, giving overlay entries and tombstones precedence over base
  entries identically to `merge_scan`.
- `pgarbor_core::txn_kv::TxnKv::scan_rev` records the SSI range lock on `(lower, upper)` and merges
  the snapshot's `scan_rev` with the transaction overlay via `merge_scan_rev`.
- `pgarbor_exec::node_scan::IndexScanSource` fetches backward batches via `KvRead::scan_rev`
  (re-seeking with `upper = Excluded(last_key)`), keeping built posting-list runs intact across
  batch boundaries and emitting each posting list in ascending rowid order as in PostgreSQL 18.7
  (`src/backend/access/nbtree/nbtsearch.c`, `_bt_readpage`).
- Follow-up wiring outside this amendment's initial file set (required for full end-to-end O(log N)
  execution on persistent trees, shared catalogs, `later` catalogs, parallel workers, and cursors):
  - `pgarbor-storage`: `btree::long_key` reverse key iterator, `container/snapshot.rs`
    (`TreeSnapshot::scan_rev`), `container/tree_writer.rs` (`TreeWriter::scan_rev`), and optional
    `btree::RevIter` re-export in `btree/mod.rs`.
  - `pgarbor-core`: `shared_keys::scan_rev`, `later::LaterCatalog::scan_rev`,
    `txn::TxnSnapshot::base_scan_rev` / `KvRead::scan_rev`, `txn::OwnView::scan_rev`, and
    `engine::BranchHead::scan_rev`.
  - `pgarbor-exec`: `ExecTxn::view_scan_rev_vec` (plus `Overlay::view_scan_rev` /
    `TxnKv::scan_rev_in`), `Reader::scan_rev`, `MemTxn::scan_rev`, `ExecCatalogStore::scan_rev`,
    `LatestKv::scan_rev`, `LatestCatalog::scan_rev`, `AsOf::scan_rev`, and
    `AsOfStatement::scan_rev`.
  - `pgarbor-catalog`: `WithOids::scan_rev`.
