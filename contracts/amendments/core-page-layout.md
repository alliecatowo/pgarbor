# Core, exec: slots follow how many tuples fit a heap page

Changes `pgarbor-common-row-versions` (position of a version) and the `ExecTxn` methods that hand it out.

- A slot is `block * 291 + offset`. A block takes only the versions that fit an 8 kB page: tuple size (header,
  null bitmap, alignment, TOAST), line pointer and `fillfactor` (`pgarbor_common::page::PageFill`). The other
  slots of the block are never used.
- An inserted row takes its slot as row id when that is still free, so row ids have gaps. `ctid`, tid ranges,
  BRIN blocks, `TABLESAMPLE` and relation sizes read the same blocks.
- `ExecTxn::alloc_rows(relid, sizes, reserve)` returns `NewRows { rows: Vec<(rowid, slot, moved)> }`;
  `alloc_slot_near(relid, page, size, reserve)`; new `alloc_placed_slots(relid, sizes, reserve)`.
- The file format does not change. The fill of the last page is not stored: after a reopen it is estimated from
  the next tuple's size, and space of rolled back inserts past the last row is forgotten.

## Known differences from PostgreSQL 18.6

- A row that does not fit the last page is not put into room left on an earlier one (free space map).
- An UPDATE does not reuse room that page pruning frees on the old row's page.
