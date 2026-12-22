# pgarbor-core / pgarbor-exec / pgarbor: what a subtransaction takes along

- `Savepoint` remembers the enclosing level's read-only setting. It holds again after RELEASE and
  ROLLBACK TO, and for the block that `AND CHAIN` starts after a rolled-back one. New
  `Txn::is_read_only_outside_savepoints`.
- New `Txn::initial_options`: the characteristics a transaction started with. `AND CHAIN` returns to them after
  a block that failed outside any savepoint.
- `EngineServices::subtransaction_started` / `subtransaction_ended(rolled_back)`: PL/pgSQL tells the session
  about its EXCEPTION blocks. The session drops the LISTEN, UNLISTEN and NOTIFY of a rolled-back one, and
  of `ROLLBACK TO`. A failed statement alone no longer drops them: the savepoint may be rolled back to.
