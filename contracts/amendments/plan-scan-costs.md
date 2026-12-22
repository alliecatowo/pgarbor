# plan / exec: statistics and costs for scans of one table

* `BitmapIndexScan::bounds` is new: the key range of a btree index, which then has no `probes`. A btree
  that bounds a scan can now feed a bitmap heap scan; the planner picks it over an index scan by cost.
* Sizes and selectivities of base tables come from the recorded statistics (`relstats.rs`). A table that was
  never counted is taken to have ten full pages, as in PostgreSQL. `PlanOptions::default_table_rows` is
  left for relations the catalog does not know.
* Building a btree over existing rows records `relpages` and `reltuples` of the table and the index.
* An index that bounds a scan still wins over a sequential scan whatever the costs, unless
  `enable_indexscan` is off: nothing tells the planner how much a table has grown since it was counted.
* `NodeActual::scan` (`ScanCounters`) carries index searches, rows removed by a recheck, heap blocks and bitmap
  rows for EXPLAIN ANALYZE. Heap blocks follow PostgreSQL's page layout for rows of typical width.
