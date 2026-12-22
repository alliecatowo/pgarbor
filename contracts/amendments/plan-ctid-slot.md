# Plan, exec, types: the row identity slot is a `ctid`

- `tid` values are `Datum::Int8`: `(block << 16) | offset` (`pgarbor_types::tid`).
- The slot of a scan with `with_rowid` is the row id in the form of a `tid`, no longer the raw row id.
  `tid::from_rowid` makes it in the scans; `tid::to_rowid` reads it back in ModifyTable and LockRows. A row
  of an inheritance member carries `ROW(member oid, row id)`.

The `ctid` a query reads is a separate slot since `pgarbor-common-row-versions.md`, which also lists the differences
from PostgreSQL 18.6.
