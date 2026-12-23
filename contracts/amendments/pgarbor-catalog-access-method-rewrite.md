# FollowUp::RewriteAccessMethod for SET ACCESS METHOD

`pgarbor_catalog::ddl::spec::FollowUp` gains the variant `RewriteAccessMethod { table: Oid }`.

PostgreSQL's `ATPrepSetAccessMethod` marks a change of access method on a relation with storage (table or
materialized view) as an `AT_REWRITE_ACCESS_METHOD` (8) rewrite, and the rewrite phase fires a `table_rewrite`
event with that reason. `set_access_method` queues this follow-up when the method really changes and the
relation is not a partitioned table (which has no storage). `pgarbor-exec` runs it as
`event_trigger::table_rewrite(table, 8)`. No rows move: storage is the same for every access method.

Consumers that match `FollowUp` exhaustively must handle the variant. `ddl_followup::run_followups` runs it
before the executor is entered, like `RewriteTable`; `run_one` refuses it, as it refuses `RewriteTable`.
