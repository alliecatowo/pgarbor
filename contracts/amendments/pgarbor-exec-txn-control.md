# pgarbor-exec: transaction control in procedural code

- `ExecTxn::end_and_restart` ends the transaction and continues in a new one in place
  (`Txn::end_and_restart`); the default is 0A000.
- `GucAccess::transaction_boundary` and `EngineServices::transaction_ended` let the session unwind
  what it holds per transaction in the middle of a statement.
- A statement that ended a transaction is never retried.
