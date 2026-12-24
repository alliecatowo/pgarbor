# Common, core, exec, branches: physical order of rows

A sequential scan returns rows by the position of their version, as in PostgreSQL: an UPDATE writes the new version
after the others, and that is where the next scan finds it. Rows stay keyed by row id.

## Stored

- `RowHeader` has two more fields. `root`: the slot index entries point at, which a heap-only update keeps (flag
  0x40, `zigzag(root - slot)`, when it differs from `slot`). `moved`: the row is out of place, so the order of the
  row ids does not give its position (flag 0x10). The marker bits stay `0xA8`.
- Every row with `moved` has a record in key space 3: `00 00 00 03 "pos:" [relation u32 BE] [slot u64 BE]` ->
  `[row id u64 BE]`. It is written with the version and removed by the transaction that ends the version, with
  `put_fresh` and `delete_fresh`, under the lock of the row. `compare` skips these keys like slot counters
  (`rowver::is_version_key`).
- INSERT gives out row ids and slots together, so inserted rows are in place. UPDATE marks the row. VACUUM FULL and
  a rewriting ALTER TABLE give new slots in physical order and mark only the rows outside the longest ascending run
  of row ids; CLUSTER stores its rows in ascending order. New storage removes the records.
- Files of older versions stay readable. A row they updated has a slot but no mark: it is scanned where its row id
  is until it is written again.
- CONTRACT (`pgarbor-storage`): superblock feature bit 32, `FEATURE_ROW_PLACEMENT`, is required. New files carry it
  and every commit sets it, so a PGArbor from before this change refuses such a file when it opens it ("unsupported
  features") instead of misreading rows with the new flags. A file it only read stays as it was.

- VACUUM (not FULL) looks for the slots below the table's slot counter that are neither the `slot` nor the `root` of
  a row, while no other transaction is open. It stores them as runs under `00 00 00 03 "pos:" [relation u32 BE]`
  (`rowver::encode_free_slots`) and gives them to the slot counters in memory. A process that opens the file takes the
  stored runs less the slots of `pos:` records. If VACUUM keeps dead line pointers (`INDEX_CLEANUP`, few pages),
  only slots that were free before stay free.
- `Txn::alloc_rows` returns `NewRows`: the first rows fill free slots, lowest first, and are marked. `alloc_slot_near`
  prefers a free slot on the page of the old version.

## Read

- `HeapCursor::new` and `for_query` merge the rows in place with the marked ones by slot. `by_rowid` and `seek` keep
  the order of the row ids, for BRIN ranges and the replay of `heap_space`.
- A bitmap heap scan returns rows by `root`. Without marked rows that is the row id order it reads anyway.
- An update is heap-only if no index but a BRIN one uses a changed column and the new slot is on the page of `root`,
  at as many rows of the new size as fit a page.

## Known differences from PostgreSQL 18.6

- An index scan returns rows with equal keys by row id, not by `ctid`.
- Page pruning does not free line pointers before a VACUUM, and `ctid` still counts 291 rows to a block. So with a
  fillfactor below 100, or many updates that fill a page, the new version can be in another place, and a row that is
  too wide for the space VACUUM freed is put there all the same.
- VACUUM frees no slot while any other session has a transaction open, even one without a snapshot.

## Slots that were left

A version that is deleted or replaced writes `"gap:" relid slot -> ""` in key space 3
(`rowver::vacated_key`) in the same transaction. A sequential scan returns a moved row without reading on to
the next row in place when every slot before it is that of a moved row, has such a record, or is in the list
of free slots. So after an UPDATE of every row, `SELECT ... LIMIT 1` does not read the table's tree, and as
in PostgreSQL it reads one dead space after another until VACUUM has run. VACUUM deletes the records of the
slots it lists as free; TRUNCATE, rewrites and DROP delete all. The keys are not content
(`is_version_key`). A slot without a record only makes the scan read on, so files of older builds need no
change.
