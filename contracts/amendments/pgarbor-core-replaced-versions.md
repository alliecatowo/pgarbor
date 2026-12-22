# Row marks tell whether a replaced version kept its key

- `Txn::end_version` and `ExecTxn::end_version` take the row lock the change needs: `ForNoKeyUpdate` when the
  replacement has the same key, else `ForUpdate` (PostgreSQL: `HEAP_KEYS_UPDATED`).
- `Txn::version_replaced(relid, version) -> Option<Replaced { key_kept, running }>` reads it back.
- `ExecTxn::lock_and_read_latest` with `ForKeyShare` returns `changed = true` under a transaction snapshot
  too. The caller compares the keys: a row whose key stayed is no conflict (`rowstore::lock_row`).
- `Txn::note_replaced` and `ExecTxn::note_replaced` report each replaced version. `rekeyed_since_snapshot(relid, rowid)`
  then tells a reader of an older version whether FOR KEY SHARE conflicts with a change on the way to the newest one
  (PostgreSQL: `heap_lock_updated_tuple`).
