# exec: sorted bulk B+tree index builder and GiST / SP-GiST tree traversal

Amends `contracts/crates/pgarbor-exec.md` (`index_maint`, `index_method`).

## Changes
- Add `pgarbor_exec::index_build`: collects pending index entries in one pass, sorts them by
  `(key, rowid)`, checks uniqueness linearly while reporting the earliest physical `rowid` on
  duplicates, disambiguates unchecked duplicates deterministically, and emits entries in strictly
  ascending order so storage takes the bottom-up bulk/splice fast path.
- Add `pgarbor_exec::gist_tree`: persistent KV-backed 2D R-tree (`[oid][col][b'G']`) supporting
  STR bulk build, penalty-guided insert with quadratic split, pruned delete, depth-first pruned
  predicate traversal (`BoxPredicate`), and NaN-safe best-first branch-and-bound KNN (`search_knn`)
  with `GistStats` visit/prune counters.
- Add `pgarbor_exec::spgist_tree`: persistent KV-backed SP-GiST quadtree (`quad_point_ops`) and
  compressed radix prefix trie (`text_ops`) under `[oid][col][b'S']`, supporting pruned box/prefix
  traversal and best-first quadtree KNN with `SpGistStats` visit/prune counters.
- Existing B+tree and catalog/heap formats are unchanged.
