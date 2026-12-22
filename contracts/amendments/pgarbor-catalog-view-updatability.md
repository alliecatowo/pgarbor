# pgarbor-catalog: `SessionInfo::view_updatable_events`

New defaulted method. `pg_relation_is_updatable`, `pg_column_is_updatable` and information_schema
need the binder's view analysis, which the catalog crate cannot call (it sits below pgarbor-sql).
The executor's session implements it; the default reports no events.
