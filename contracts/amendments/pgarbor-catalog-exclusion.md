# Exclusion constraints and GiST/SP-GiST

- `ConstraintSpecKind::Exclusion` now carries method, keys, one operator OID per key, INCLUDE and the
  predicate.
- `model::Constraint` gains `exclusion_ops` (`conexclop`), serde-defaulted so stored catalogs still load.
  The backing index has `exclusion = true`.
- `KeyRule::Scan` (GiST, SP-GiST): one entry per row and key, NULL or not; every match is rechecked.
- `pgarbor_core::Txn::scan_latest` / `ExecTxn::latest_scan_vec`: read the latest commit merged with own
  writes, for checks made under a lock that excludes concurrent writers.

Known differences from PostgreSQL: writers of one exclusion constraint wait for each other until commit,
also when their rows do not conflict; the conflict search scans the table; elements must be plain columns.
