# Common, core, plan, exec, branches: row versions behind `xmin`, `xmax`, `cmin`, `cmax` and `ctid`

## Stored value of a table row

`header ++ tuple`. The tuple is unchanged and starts with its format byte, 0x01 or 0x02. The header
(`pgarbor_common::RowHeader`) starts with the marker `0xA8 | flags`:

| Field | Encoding | Present |
|---|---|---|
| `xmin` | varint | always |
| `cid` | varint | flag 1, when not 0 |
| `xmax` | varint | flag 2, when not 0 |
| `slot` | zigzag varint of `slot - rowid` | flag 4, when they differ |

A value without the marker comes from a file written before this change. It reads as
`RowHeader::frozen(rowid)`: `xmin` 2 (PostgreSQL's `FrozenTransactionId`), no command, no `xmax`, slot = row id.
The next UPDATE of the row writes a header. An older PGArbor cannot read rows with a header.

## Identity and position

- The row id stays the key of the row, its identity in indexes, and its identity between branches. UPDATE and
  VACUUM FULL keep it.
- The slot is the position of the version, shown as `ctid` (`tid::from_rowid(slot)`, 291 per block). INSERT and
  UPDATE take the next slot of the table.
- TRUNCATE, VACUUM FULL, CLUSTER, REFRESH and table rewrites start new storage, whose slots start at 1.
  Rows move there in physical (slot) order, or in index order for CLUSTER. ROLLBACK restores the old storage.
- Slot counters live in memory. The commit of a transaction that moved rows also stores the counter (branch
  metadata key `"slots:" ++ relid`), one key per table with a reserve of 1/1024, so writes need no extra page per
  row. Without that key the counter starts after the largest row id.

## Transaction and command ids

- The next transaction id is directory metadata (`next_xid`), written with every commit, exported and detached
  with a branch. A subtransaction that writes has an id of its own.
- `Txn::next_command` gives each statement that writes or locks a command id. ROLLBACK TO does not take ids back.

## Who ended a version

`xmax` of a version that another transaction deletes, updates or locks is a mark in engine memory
(`pgarbor_core::rowmarks`), keyed by storage and slot. Marking a row writes no page. Marks outlive ROLLBACK, as in
PostgreSQL, where a visible row keeps the `xmax` of a failed delete or a finished lock. A version written and ended
by one transaction shows a combo command id. `cmin` and `cmax` show the same field, as in PostgreSQL.

## Plans

- `ROWID_ATTNUM` (-7) names the row identity slot (`with_rowid`) that UPDATE, DELETE, MERGE, row locks and
  `CURRENT OF` use. It is not `ctid`.
- `system: Vec<i16>` on SeqScan, IndexScan, BitmapHeapScan and `ConflictSpec`: system columns after that slot.
  `LockTarget::system` and `ModifyTableNode::target_system` tell which input slots to refresh when a lock finds a
  newer version. `ModifyTableNode::returning_system`: system columns after each `tableoid` of the RETURNING input.
- `ExecTxn` has `alloc_rows`, `alloc_slots`, `new_storage`, `write_xid`, `next_command`, `lock_version`,
  `end_version` and `version_state`.

## Branches

`compare` skips slot counters and compares rows of relations by `RowHeader::content`. Apply and dump work on SQL
values, so applied rows get versions of the target branch.

## Known differences from PostgreSQL 18.6

- Blocks hold 291 rows whatever their width. (VACUUM makes space for new versions since `exec-row-order.md`.)
- (The order of a sequential scan is that of the slots since `exec-row-order.md`.)
- `ctid = ...` is a filter on a sequential scan. There is no Tid Scan or Tid Range Scan.
- Marks are lost when the file is closed, and the oldest finished ones above 65536 runs: `xmax` reads 0, as after a
  freeze.
- A DDL statement consumes one command id. PostgreSQL consumes one for each catalog step.

## System catalogs and sequences

- Catalog rows are computed from stored objects. An object's stored value (`persist::codec`, `FORMAT_V2`) starts
  with the versions of the catalog rows it stands for (`row_versions::ObjectVersions`): transaction and command
  that created it, and those that last changed each part with a row of its own (a column, a default, the row
  type, ...). A part changed when its content changed. `CatalogTxn::written_by` names the writer.
- Values without versions (`FORMAT_V1`, older files) read as `xmin` 2. Compiled-in objects have `xmin` 1, as
  rows of the bootstrap transaction do in PostgreSQL. An older PGArbor cannot read values with versions.
- `ctid` is the place of the row among all rows of the catalog, 291 per block. `VirtualScan::system` lists the
  columns a query reads; with `ctid` among them the scan does not skip rows.
- `xmax` is 0, and `cmin` and `cmax` show the writing command. `pg_depend` and `pg_shdepend` rows have the version
  that created the dependent object.
- The row of a sequence is at `(0,1)` with `xmin` 2, as in PostgreSQL.
- `SessionInfo::notice` (default: drop it) lets a catalog function send a message; `amvalidate` uses it.

Differences: rows initdb changes after the bootstrap have `xmin` 1 too; dropping an object moves the rows behind
it; a statement that writes a catalog row without changing it keeps the row's version.

Still 0A000: `xmin`, `cmin` and `cmax` of large objects (PLN-01), and system columns in policies, ALTER COLUMN TYPE USING,
COPY FROM WHERE (SQL-42) and trigger WHEN conditions (SQL-28).
