# pgarbor-core / pgarbor-exec: pinned statement snapshot

`Txn` gains `pin_snapshot`, `exchange_pinned_snapshot` and `unpin_snapshot`, mirrored on `ExecTxn`
(no-op defaults). PostgreSQL takes a utility statement's snapshot before it locks anything, while
PGArbor restarts a READ COMMITTED statement with a fresh snapshot after a DDL lock wait. REFRESH
MATERIALIZED VIEW pins the first snapshot and computes the new contents with it; old rows are removed
and new ones written against the current snapshot. The session unpins when the statement ends.
