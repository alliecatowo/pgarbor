# plan / exec: Tid Scan and Tid Range Scan

* `SeqScan::tid` (`TidSearch`) is new: the scan looks rows up by ctid. `filter` has the other quals only; the recheck of
  a row that another transaction changed tests both.
* A look-up takes `ctid = value`, `ctid = ANY (array)`, an OR of them, or `CURRENT OF`, which always makes a Tid Scan. A
  range reads the table and drops the rows outside it without counting them.
* The planner compares the costs with the other scans (`cost_tidscan`, `cost_tidrangescan`). `PlanOptions` has
  `enable_tidscan`. A join on ctid is not looked up per outer row.
