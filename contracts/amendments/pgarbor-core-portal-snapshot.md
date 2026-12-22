# pgarbor-core / pgarbor-exec: pinned read views

A suspended portal keeps reading the data of its first Execute.

- `ReadView` may carry the `TxnSnapshot` it was opened on; `TxnKv::get_in` / `scan_in` use that
  tree instead of the transaction's current snapshot.
- New `TxnKv::open_pinned_view`, `ExecTxn::open_pinned_view` and `PlanStream::pin_snapshot`.
- `FOR UPDATE` / `SHARE` plans are not pinned.
