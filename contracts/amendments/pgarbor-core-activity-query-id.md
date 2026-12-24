# pgarbor-core: Activity.query_id

`session::Activity` gains `query_id: Option<i64>`, set by the statement runner while `compute_query_id`
is `on` or `regress`, and copied into the `pg_stat_activity` diagnostics row.
