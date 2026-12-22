# pgarbor-plan: what is wanted of the rows of a scan

* `PlanOptions::fast_start` is replaced by `cursor_fraction: f64` (default 0: all rows are read). While the query of
  `DECLARE` is planned it is the value of `cursor_tuple_fraction`.
* `PlanOptions::work_mem: f64` is new: `work_mem` in bytes, for the cost of sorting.
* `PlannerState::wanted: Option<Wanted>` replaces `wanted_order`. `LIMIT`, `ORDER BY`, `GROUP BY`, `DISTINCT` and
  `MIN`/`MAX` say in it what becomes of the rows of the scan below them, and `index::choose_scan` compares the costs of
  the ways to read the table with that work added (`wanted::Ways`).
* `index::choose_scan` takes that `Wanted` in place of an order and a flag.
