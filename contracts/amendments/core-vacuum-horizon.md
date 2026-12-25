# Core, exec: VACUUM decides row by row which dead rows a snapshot may see

Changes `core-page-space` and `core-vacuum-room`.

- Before, one dead row that a snapshot could see kept VACUUM from freeing any slot of its table. Now the slot
  of a version stays taken only while the transaction that ended it is not older than every snapshot
  (PG `HeapTupleSatisfiesVacuumHorizon`, `OldestXmin`).
- The value of `vacated_key` for a deleted or replaced version is `'x'`, then the id (u64 BE) of the top
  transaction that did it (`rowver::vacated_value`). It was empty. No feature bit: older builds take a value
  that is not 8 bytes long to name one slot, as before.
- An empty value is of an older build: its transaction ended before the file was opened, so every
  snapshot sees it.
- The old rows themselves are kept by the storage snapshots, whatever VACUUM frees: this decides which
  `ctid` and page room new versions may take.

## Known differences from PostgreSQL 18.7

- A row that is updated again and again is one record for the size accounting: while its latest update is
  recent, VACUUM keeps the index entries of its older versions too.
