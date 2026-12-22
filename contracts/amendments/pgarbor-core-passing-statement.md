# pgarbor-core / pgarbor-exec / pgarbor: statements without a transaction snapshot

- `Txn::begin_passing_statement` / `end_passing_statement`: LOCK TABLE and CHECKPOINT read what is committed
  now and leave the transaction without a snapshot, as in PostgreSQL. The next statement takes it, after the
  lock was granted, and `SET TRANSACTION` stays allowed. DEALLOCATE and DISCARD do take the snapshot.
- `Txn::can_restart_statement`: READ COMMITTED, or a passing statement at any isolation level.
- `ExecTxn::catalog_moved_on`: DDL was committed since the statement read the catalog, and it can start again.
  LOCK TABLE then checks that its name still means the relation it locked, and otherwise gives the lock back
  and looks the name up again.
