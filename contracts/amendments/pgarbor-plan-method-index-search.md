# Row-by-row scans of hash, GiST and SP-GiST indexes

* `pgarbor_plan::plan::IndexScan` gains `method: Option<MethodSearch>`, the search of an index of another method
  than btree, which has no `bounds`.
* `MethodSearch` holds `probes`, `order_by` (EXPLAIN `Order By`) and `backward` (PG `amcanbackward`: hash only).
