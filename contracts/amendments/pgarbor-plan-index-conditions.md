# plan / exec: every condition on an index, and combined bitmaps

* `IndexBounds::not_null` is new: the range leaves out the NULLs of the first key column without an equality.
* `IndexScan::tested` and `BitmapIndexScan::tested` are new: positions in `index_cond` of conditions that do not bound
  the range (`b = 2` on an index over `(a, b)`, a second upper end). The executor tests them on the entries, or on
  the row when an entry does not hold every column they read. Rows that fail are not counted anywhere.
* `index_cond` lists the conditions by key column with the key on the left, as PostgreSQL does. `a = 1 OR a = 2` is
  there as `a = ANY ('{1,2}')`, a boolean key as `key = true`.
* `NodeKind::BitmapAnd` is new. Its children are bitmaps like those of `BitmapOr`; once no row is left the
  remaining children do not run.
* `IndexMatch` carries the bounds, the conditions with their key columns, and the conjuncts they were made from.
* `bitmap_paths.rs` chooses between one index, `BitmapOr` and `BitmapAnd` by PostgreSQL's costs. A search of an index of
  another method than btree takes part only as an arm of a `BitmapOr`.
