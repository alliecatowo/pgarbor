# pgarbor-exec: SET TRANSACTION from procedural code

`ExecTxn` gains a defaulted `set_transaction_modes(modes, no_query_yet)` and core `Txn` gains
`release_snapshot()`. PostgreSQL takes no snapshot after COMMIT/ROLLBACK in a procedure until the first
query, so `SET TRANSACTION` is still accepted there.
