# Parallel plans run in threads

Contract changes for `Gather` and `Gather Merge`.

- `pgarbor-plan`: `NodeKind::Gather(GatherNode)` and `AggregateNode::split` (`AggSplit`). `PlanOptions::parallel`
  (default: no parallel plans). The pass `parallel::parallelize` runs after `setrefs::finalize`, leaves the serial
  plan's shape and join order alone and only adds these nodes where the PostgreSQL cost parameters favour them.
  `ScanCounters::workers_launched` for EXPLAIN ANALYZE.
- `pgarbor-types`: `AggState: Send`, with `partial` and `combine` (PostgreSQL's combine functions).
- `pgarbor-core`: `TxnKv<'t, B = &'t mut Txn>`; `Txn::reader` gives a view through a shared borrow.
- `pgarbor-exec`: `ExecTxn::parallel_reader`, `RowSource::take_partial`. Each participant builds its own operators
  and execution context. Driving scans share their rows in batches; results are put back in serial scan order.
