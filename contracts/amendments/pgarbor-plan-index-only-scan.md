# Index-only scans

Amends `plan.rs` (`IndexScan`), `context.rs` (`PlanOptions`), `logical.rs` (`LogicalScan`), invariant 4 of
`contracts/crates/pgarbor-plan.md`, `ExecTxn` and `RelationStats`. Builds on `exec-index-stored-columns`.

* `IndexScan::index_only: Option<IndexOnly>` lists the table columns the index holds. The row still has the
  table's layout, so parents and expressions do not change; the other slots are NULL. In `PlanNode::vars` such a
  slot has a stand-in variable that no expression names. An expression that reads one anyway is an internal
  error (XX000) when the plan is finished, never a silent NULL.
* `LogicalScan::reads` lists the columns the query reads, collected from the whole statement level. `None`
  (tables of data-changing statements, among others) rules an index-only scan out. So do row identities, system
  columns and whole-row references.
* `PlanOptions::enable_indexonlyscan` is the setting of that name.
* Visibility: index entries are read through the snapshot or read view of the rows, so an entry is there exactly
  when its row is visible. No visibility map decides about results.
* `ExecTxn::note_read` makes the row count as read for SERIALIZABLE, as the page lock of PostgreSQL does.
* `RelationStats::visible_below` is the first row id VACUUM did not see. It feeds `Heap Fetches` and the
  planner's all-visible share only. `Heap Fetches` leaves out entries of dead row versions, which PostgreSQL also
  visits until a scan has marked them.
