# Reuse heap space while snapshots overlap

Extends [heap page room](core-page-space.md) and [physical scan order](exec-row-order.md). Applies to ordinary VACUUM and the autovacuum worker. VACUUM FULL retains its separate rewrite path.

## Transaction and executor interface

- `Txn::end_sized_version` and `ExecTxn::end_sized_version` accept the previous tuple's physical byte count alongside its row header. The existing `end_version` remains available when the caller lacks that measurement.
- `Txn::begin_vacuum_slots` and `ExecTxn::begin_vacuum_slots` extend the free-slot scan with a callback for each retained version. Arguments are slot, root line pointer and tuple bytes. The simple `begin_free_slots` cannot represent retained versions and skips such a scan.
- A committed delete or replacement keeps its slot run, size and heap-only update root in the existing in-memory row mark queue until older readers finish. Adjacent versions with a common size and independent roots share one run. Rollback and savepoint restoration discard their runs as before.
- Under the relation Share lock, the collector considers transactions in the same branch and database and the exported/imported snapshot horizon. An idle read-committed transaction without a writer ID or held snapshot does not pin space. The collector removes expired runs from the queue before reuse so later cleanup cannot clear new marks on the same slots.
- The executor counts retained tuples alongside the current scan, reserving their aligned bytes and both line pointers. Index cleanup that retains dead pointers still limits reuse to old holes. The persisted page-room and position records keep their existing formats.

## Conservative cases

The cutoff uses transaction start IDs. It can retain extra versions during a long transaction, including versions written after its snapshot. Exported snapshots can also delay reuse outside their database. A version without a measured size, including a decoded two-phase record, delays the table scan while its readers remain. No additional bytes are written to the prepared transaction or database format.

## Checks

The integration tests in `page_room.rs` exercise a reader between two deletes, a heap-only update, an imported snapshot, idle read committed, an unclosed file image and 80 rounds of staggered readers. For the 1,000-row workload PostgreSQL 18.7 starts at 18 pages and holds at 28 at rounds 20, 40, 60 and 80. The worker test in `autovacuum.rs` checks that it reuses an older hole and preserves a reader-visible tuple on the same page.
