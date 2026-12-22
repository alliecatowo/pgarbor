# exec: transaction id assignment and next-id peek

Amends `contracts/crates/pgarbor-exec.md` (`ExecTxn`) and `contracts/crates/pgarbor-core.md` (`Txn`, `Engine`).

- `ExecTxn` gains three methods with defaults: `xid_assigned()` (default false), `request_xid()` (default no-op)
  and `next_txn_id()` (default `txn_id() + 1`). `TxnKv` forwards them to core; `MemTxn` models `txid_current()`
  assignment only (it has no writes).
- Core `Txn` tracks `xid_requested`; `xid_assigned()` is `wrote || xid_requested`. `Engine::peek_next_txn_id()`
  reads the allocator without allocating.
- Behavior: `txid_current()` assigns the id, so `txid_current_if_assigned()` returns it afterwards;
  `txid_status(x)` for `x >= next_txn_id()` raises 22023 `transaction ID x is in the future` (x read as unsigned).
