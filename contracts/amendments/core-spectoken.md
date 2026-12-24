# Speculative insertion tokens

`LockTag` (CONTRACT) gains `SpeculativeToken { branch, database, xid, token }`, shown in `pg_locks`
as `spectoken` with `transactionid` and `objid`; `LockTagInfo` gains `xid`.

`ExecTxn` gains `speculative_begin`, `speculative_end`, `speculative_row`, `wait_for_speculative` and
`rows_behind_key`, with single-session defaults. The writes between begin and end can be taken back
without a subtransaction: the rows keep the transaction's `xmin`, and locks other than the keys taken
meanwhile stay, as PostgreSQL's do.
