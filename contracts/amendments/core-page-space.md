# Core, exec: room per heap page, its reuse, and pruning

Replaces the free slot list of `exec-row-order` as the source of new slots; extends `core-page-layout`.

- VACUUM writes, per table, `page_room_key(relid)` = `"pos:" relid [0x00]`: the slot counter of the time, and for each page with room
  `block, free bytes, next line pointer, unused line pointers` (`rowver::PageRoom`, varints). The list of
  empty slots under `positions_key` stays; scans in physical order read it.
- `ExecTxn::free_slots(relid, runs, rooms)`.
- Required feature bit `FEATURE_PAGE_ROOM` (1 << 36), set by the VACUUM that first records room. A file
  without the record but with a slot list (older builds) has its listed slots reused as before; the next
  VACUUM records its pages.
- Inserts choose their page as PostgreSQL does: the current target, then a listed page, then the end. An
  update stays on the page of the old version when it fits there, pruning versions ended by committed
  transactions that no snapshot needs; heap-only ones free their line pointers.

## Known differences from PostgreSQL 18.6

- Dead versions and the room of pages no VACUUM saw are kept in memory: after a reopen they wait for VACUUM.
- A page is pruned by updates on it, not by reads.
- Versions ended by a two-phase commit after a restart wait for VACUUM.
