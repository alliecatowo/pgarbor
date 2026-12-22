# DDL works on the rows committed when it has its lock

- `ExecTxn::lock_relation` in a utility mode (SHARE UPDATE EXCLUSIVE and stronger) moves the statement
  snapshot to the latest commit once the lock is granted. If the catalog changed since the statement was
  bound, it fails with `catalog_retry` instead. A transaction snapshot moves only in the transaction's
  first statement.
- `ExecTxn::ensure_rewrite_snapshot(&mut self, tables)` fails with 40001 only when the snapshot lacks
  committed changes of one of `tables`, not after any other commit.
- `rowstore::delete_relation_data` (DROP, TRUNCATE, rewrites) always deletes what is there as of the latest
  commit; `delete_relation_data_latest` is gone.
- `alloc::next_oid` also starts above every relation OID that still has data in a tree.
- A query portal starts again under READ COMMITTED like a statement of the simple protocol: bound and
  planned against the new catalog, before its first row.
