# Live table sizes for the planner

Replaces `pgarbor-plan-01-row-count-hints`, whose deferral is lifted. Amends `PlanContext`, `ExecTxn`,
`RelationStats` and `invalidation::diff`.

* The engine already counts, per table and branch, the rows ever inserted and the row versions written to the
  current storage: the counters that hand out row ids and `ctid` slots. `Txn::rows_written` reads them without
  taking any. They include rolled-back and deleted rows, whose pages PostgreSQL's estimate includes as well.
* `RelationStats::counted_at` keeps both counters as of the last ANALYZE or VACUUM.
* `PlanContext::rows_written` replaces the `table_rows` hints. Pages = the counted pages plus those the versions
  written since then need; rows = pages times the counted rows per page (PG `estimate_rel_size`). A table nobody
  counted has at least ten pages. Without the function, or for statistics recorded before this amendment, the
  recorded sizes hold as they are.
* `invalidation::diff` reports a relation whose statistics changed, so ANALYZE and VACUUM replace cached generic
  plans. Growth alone does not, as in PostgreSQL. Sizes steer costs only: a plan returns the right rows whatever
  the table holds when it runs.
