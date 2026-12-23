# GIN pending list and BRIN block numbering (exec)

`pgarbor-exec` heap_space's index record (`IndexSpace`, the `spc:` key of an index) gains a third number,
`pending_from`: the row id from which an index's entries are on its GIN pending list. The value is
`[pages u32][missing u64][pending_from u64]`; a record of the earlier two-number form is read with
`pending_from = 0`.

The pending list is not stored. `gin_clean_pending_list` and VACUUM set `pending_from` to the table's
next row id; the pages it reports are those of the entries of rows from `pending_from` on, laid out as
PostgreSQL's pending list is (index tuple of the item and 4 bytes of line pointer, packed into 8160-byte
pages). Index build sets it too, so a built index starts with an empty list. `fastupdate` does not change
the list, and `gin_pending_list_limit` does not flush it during inserts: that is not implemented.

BRIN ranges: `index_method/brin.rs` stores `rows per page` as the block size of `ctid` numbering
(`tid::OFFSETS_PER_BLOCK`), not an estimate from the column widths. Block `b` is the rows whose `ctid`
block is `b`. Indexes built earlier keep the figure they stored.
