# Core, exec: per-`xid` dead-version buckets in `heap_space`

Supersedes the known difference in [`core-vacuum-horizon.md`](core-vacuum-horizon.md) and extends
[`exec-heap-space.md`](exec-heap-space.md).

## Summary

- `DeadRow` previously stored a single scalar `xid: u64` per `(table, rowid)`, folding earlier dead
  versions' bytes into `hole` and index entries into `stubs` while overwriting `xid`. A recent update
  therefore pinned all older dead versions, index entries, stubs, holes, and TOAST chunks until the
  latest update fell below `recent_from`.
- `DeadRow` now stores a sorted `Vec<DeadBucket>` keyed by ending transaction `xid` (capped at
  `MAX_DEAD_BUCKETS = 64`; when full, the two oldest buckets coalesce so newer transactions keep
  per-`xid` granularity).
- Page pruning in `updated` and `deleted_with_cache` still converts earlier buckets' tuple `bytes` into
  `hole` (minus the new version's aligned size) and sets `stubs = entries`, keeping each transaction's
  `entries`, `stubs`, `hole`, `chunks`, and `chunk_bytes` in its own bucket and dropping buckets that
  become completely empty.
- `left` / `left_page` now carry `left_xid` so previously deferred line pointers from older VACUUMs
  are also reclaimed independently of newer dead buckets.
- `Survey::place_dead` splits buckets at `self.recent_from` so old buckets count as removable
  (and flag `referenced` when `old_sum.entries > 0`), while recent buckets count toward `recent_*`
  (and flag `recent`).
- `Vacuumed::remove_dead` reclaims buckets with `xid < self.recent_from` (converting them to stubs when
  `keep_entries` is set, preserving only TOAST chunks when `toast == false`, or deleting them when
  `main && !keep_entries && toast`) while retaining buckets with `xid >= self.recent_from` verbatim.

## Wire compatibility

- Single-bucket (or empty) rows where `left == 0` or `left_xid == bucket.xid` continue to encode in the
  existing 10-number LEB128 v1 format.
- Multi-bucket rows (or single-bucket rows with a distinct `left_xid`) encode with the non-canonical
  LEB128 prefix `[0x80, 0x00]` (which `put_number` never emits), followed by LEB128 integers:
  `left, left_page, left_xid, bucket_count, [xid, versions, bytes, hole, stubs, entries, chunks, chunk_bytes] * bucket_count`.
- `DeadRow::decode` continues to decode legacy v0 (7 numbers), v0b (9 numbers), and v1 (10 numbers)
  records identically, setting `left_xid = xid` when `left > 0`.
