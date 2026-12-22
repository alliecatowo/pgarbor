# Amendment: table locks held by the session

Status: landed with the REINDEX CONCURRENTLY lock fix.

## Change

- `pgarbor-exec::ExecTxn` gains `lock_relation_session(relid, mode)` and
  `unlock_relation_session(relid, mode)`; `pgarbor-core::Txn` gains the methods of the same names.
  The grant has `LockScope::Session`, so it outlives a commit inside the statement.
- `REINDEX ... CONCURRENTLY` holds SHARE UPDATE EXCLUSIVE this way on the table, the original
  indexes and their copies, as PostgreSQL does, and gives them back on success and on error.
