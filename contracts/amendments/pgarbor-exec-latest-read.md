# pgarbor-exec / pgarbor-core: latest-snapshot reads for referential integrity

`ExecTxn` gains `begin_latest_read` / `end_latest_read` (backed by `Txn::begin_latest_read`):
between the two, reads see the latest committed data merged with the transaction's writes. PG's
RI queries do the same (`ri_triggers.c`, `detectNewRows`), so a parent delete sees children
committed while it waited. No locks or writes are allowed inside the scope.

`TxnKv::delete` reports a row as existing when it was committed after the statement snapshot
(READ COMMITTED), so a referential action really deletes it.
