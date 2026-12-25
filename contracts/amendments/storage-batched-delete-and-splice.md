# storage: single-pass batched delete, subtree-drop range delete, and right-edge subtree splice

Amends `contracts/crates/pgarbor-storage.md` (`btree::delete`, `btree::bulk`, `WriteBatch`).

## Changes
- `WriteBatch`: add `is_all_deletes`, `delete_many`, `from_deletes`, and `coalesce_sorted_keys`.
- `btree::delete`:
  - Add `pub fn delete_batch(sink, root, keys: &mut [&[u8]]) -> Result<(PageId, u64)>` sorting and
    coalescing keys before calling `delete_sorted`.
  - Rewrite `delete_sorted` to walk the tree once, partitioning keys across children, skipping
    untouched subtrees, filtering leaf bytes directly from `LeafSpan` offsets without decoding
    surviving entries unless rebalancing is required, dropping emptied subtrees, and coalescing /
    rebalancing affected neighbors once per subtree.
  - Rewrite `delete_range` as a single-pass subtree-dropping walk (`drop_subtree`) for routing
    intervals strictly covered by `(lower, upper)` while preserving exact `deleted` counts and
    overflow chain release.
  - Single-key `delete()` retains the zero-copy `leaf_splice` fast path.
- `btree::bulk`:
  - `build_from_sorted` checks ascending order against `Builder::last_leaf_key()` without cloning
    every key.
  - Add `build_from_sorted_slices`.
  - `apply_batch` routes delete-only batches (`len >= 16`) directly to `delete_sorted`, and large
    append-only batches (`len >= 256`) strictly past `max(root)` to bottom-up `build_from_sorted`
    plus an O(height) right-edge tree splice (`join_right`).
- On-disk format is unchanged.
