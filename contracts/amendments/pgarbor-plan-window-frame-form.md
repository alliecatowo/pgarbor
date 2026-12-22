# sql / plan: the way a window frame was written

* `WindowDef::between` is new: the frame was written with `BETWEEN`. `pg_get_viewdef` and EXPLAIN print
  `ROWS UNBOUNDED PRECEDING` or `ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW` accordingly.
* `FrameSpec` and `LogicalWindow` carry the same flag and `is_default` / `frame_is_default`, so EXPLAIN shows no
  frame when none was written. The executor uses neither.
* A window whose functions are all `row_number`, `rank`, `dense_rank`, `percent_rank`, `cume_dist` or `ntile` is planned
  with `ROWS UNBOUNDED PRECEDING` (PG `optimize_window_clauses`), which may make it the same as another window.
