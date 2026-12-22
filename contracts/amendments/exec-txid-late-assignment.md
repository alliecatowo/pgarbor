# The SQL-visible transaction id is allocated when first assigned

Supersedes the parts of `exec-txid-assignment.md` about `xid_assigned()` and the id returned.

- `Txn::id()` / `ExecTxn::txn_id()` stay the internal id reserved at begin (locks, SSI). The id SQL sees is a
  separate one, allocated from the same counter by the first write or `txid_current()`, so a snapshot taken
  before that does not count the transaction as finished.
- `ExecTxn::xid_assigned() -> bool` is replaced by `xid() -> Option<u64>` (default `None`), and `request_xid()`
  now returns the id (default `txn_id()`). Core `Txn` has `xid()` and `request_xid() -> TxnId`.
