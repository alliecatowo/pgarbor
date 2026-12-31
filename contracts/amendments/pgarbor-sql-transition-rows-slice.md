# pgarbor-sql-transition-rows-slice: `TransitionTable::rows` as `Arc<[Vec<Datum>]>`

- sql: `TransitionTable::rows` changes from `Arc<Vec<Vec<Datum>>>` to `Arc<[Vec<Datum>]>`, removing the redundant `Vec` indirection once trigger transition rows are frozen for AFTER trigger scans.
- exec: `TableChange` accumulates rows in `ChangeRows::Open(Vec<Vec<Datum>>)` without `Arc::make_mut` and freezes once to `ChangeRows::Frozen(Arc<[Vec<Datum>]>)` on first read when `change.closed` is set; `TransitionScanOp::rows` holds `Arc<[Row]>`.
- Satisfies workspace-wide `clippy::rc_buffer = "deny"` with zero behavior change.
