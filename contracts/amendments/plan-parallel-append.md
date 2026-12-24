# pgarbor-plan: parallel Append

- `ParallelOptions` has `append` (`enable_parallel_append`).
- `GatherNode` has `serial` (driving scans that PostgreSQL would run non-partially, `parallel_workers = 0`) and
  `append_aware`. Both only change what EXPLAIN calls parallel; the executor shares every driving scan as before.
