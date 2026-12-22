# Plan, exec, types: the row identity slot is a `ctid`

- `tid` values are `Datum::Int8`: `(block << 16) | offset` (`pgarbor_types::tid`).
- The trailing slot of a scan with `with_rowid` is the row's `ctid` (type `tid`), no longer the raw row id.
  `tid::from_rowid` makes it in the scans; `tid::to_rowid` reads it back in ModifyTable and LockRows. A row
  of an inheritance member carries `ROW(member oid, ctid)`.
- `with_rowid` is also set on scans whose `ctid` the query reads, not only for UPDATE, DELETE, MERGE and row locks.

A row's `ctid` follows from its storage row id: 291 rows per block (PostgreSQL's `MaxHeapTuplesPerPage`),
offsets from 1. It is unique, ordered by insertion, and never reused.

Known differences from PostgreSQL 18.6:

- UPDATE, VACUUM FULL and CLUSTER keep a row's `ctid`, because the storage row id is stable. PostgreSQL moves the row.
- Block numbers do not depend on row width, so they differ from PostgreSQL once a table outgrows its first page.
- `ctid = ...` is a filter on a sequential scan. There is no Tid Scan or Tid Range Scan.

Still 0A000: `ctid` of partitioned tables, inheritance parents, system catalogs and sequences, `ctid` in SET and
RETURNING expressions, and the MERGE source's `ctid`.
