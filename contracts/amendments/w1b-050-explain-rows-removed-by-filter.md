# Amendment: EXPLAIN ANALYZE `Rows Removed by Filter`

Status: landed with w1b-050.

## Change

- `pgarbor-plan::explain_fmt::NodeActual` gains `removed_by_filter: Option<f64>` (tuples the node's
  own `Filter` rejected, summed over loops). `None` means the operator does not count them.
- `pgarbor-exec::runtime::RowSource` gains a defaulted method `removed_by_filter(&self) -> Option<u64>`.
  `SeqScan` and `IndexScan` report it when they have a filter; `Instrumented` copies it into the node's
  stats. Index-condition rechecks are not counted.
- The text and JSON renderers insert `Rows Removed by Filter` directly after `Filter` for a node that
  has both a `Filter` property and a count, shown as the per-loop value (PG: `show_instrumentation_count`).

## Reason

PG 18 prints `Rows Removed by Filter: N` under every scan with a qual when ANALYZE is on; PGArbor
omitted the line, so `EXPLAIN ANALYZE` output differed from PostgreSQL.
