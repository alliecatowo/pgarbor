# Amendment — `txid_status` reports rolled-back transactions

Adds to the executor's `ExecTxn` view (pgarbor-exec `txn.rs`) one provided method,
`was_rolled_back(id) -> bool`, default `false`, so existing implementations keep compiling.
The engine (pgarbor-core) keeps the top-level ids of transactions that end in rollback, in
memory, in `aborted.rs`; `Txn::rollback` and `Txn::drop` record an id only when the
transaction was given one. `txid_status` / `pg_xact_status` then answer `aborted` for those
ids, as PostgreSQL reads its commit log. The set is not persisted: after a process restart an
earlier rolled-back id is again reported as `committed` until the commit log is persisted.
