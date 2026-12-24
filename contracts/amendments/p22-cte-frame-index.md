# CTE references record their WITH frame

- `RangeKind::Cte` gains `frame: usize`: the index into the binder's WITH frame stack (`Binder::cte_frames`)
  of the frame that owns the referenced CTE, as it was when the reference was bound. It is meaningful only
  while the statement is being bound; the planner and deparser ignore it.
- `CteRef` (binder-internal) gains the same `frame` field, set by `find_cte`.
- Why: a reference from a deeper query level reaches an outer CTE through the enclosing levels. The
  `levels_up` count is relative to the WITH frames open at the reference, so the walk that reads the
  CTE's row shape (`record_shape::cte_body`) cannot recover the owning frame from `levels_up` once an inner
  WITH is open. The stored index gives the owning frame directly.
