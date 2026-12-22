# pgarbor-plan: scans of WITH queries carry their alias

`CteScan` and `WorkTableScan` have `alias`, the name of the range table entry, so that text EXPLAIN can write
`CTE Scan on x y` as PostgreSQL does.
