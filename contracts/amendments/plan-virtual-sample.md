# Amendment: `plan-virtual-sample`

**Date:** 2026-12-29
**Wave:** 57 (`SQL-23`)
**Affected contract:** `crates/pgarbor-plan/src/plan.rs` (`VirtualScan`, `PlanNode::supports_backward_scan`)

## Change

Add an optional `TABLESAMPLE` specification to `pgarbor_plan::plan::VirtualScan`, matching `SeqScan::sample`:

```rust
pub struct VirtualScan {
    pub table: TableRef,
    pub system: Vec<i16>,
    pub eq_filters: Vec<(i16, BoundExpr)>,
    pub filter: Option<BoundExpr>,
    pub sample: Option<Box<TableSample>>,
}
```

Update `PlanNode::supports_backward_scan`:

```rust
NodeKind::VirtualScan(scan) => scan.sample.is_none(),
```

## Rationale

PostgreSQL 18.7 allows `TABLESAMPLE` on system catalog base tables (e.g., `pg_class TABLESAMPLE SYSTEM(10)`, `BERNOULLI(50) REPEATABLE(42)`, and `tsm_system_rows` / `tsm_system_time`), while rejecting system views (e.g., `pg_tables`) with `0A000`. Carrying `sample: Option<Box<TableSample>>` on `VirtualScan` keeps catalog sampling on the existing virtual scan path with identical backward-scan and `EXPLAIN` (`Sample Scan`) semantics and closes `SQL-23`.
