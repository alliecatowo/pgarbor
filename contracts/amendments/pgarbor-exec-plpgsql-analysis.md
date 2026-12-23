# pgarbor-exec: PL/pgSQL analysis settings

PostgreSQL analyses a PL/pgSQL statement once per session and keeps the plan, so
`transform_null_equals` changed afterwards does not affect it. PGArbor may bind a statement again, so
the session remembers the setting of the first analysis.

`EngineServices` gains `plpgsql_analysis(key, search_path: &PlSearchPath, snapshot) -> Option<bool>`
and `plpgsql_analyzed(key, analysis: PlAnalysis)`, keyed by the new
`PlStatementKey { function, body, arg_types, trigger, site, text }`; like PostgreSQL's function
cache, each set of resolved input types and each trigger is analysed on its own. The second is called only after a successful
analysis. The defaults remember nothing. The session forgets its entries on `DISCARD PLANS` /
`DISCARD ALL` and drops one whose resolved search path differs: `PlSearchPath` is the schemas searched for
relations and the creation schema, so a `$user` path is followed across roles and an equal path
spelled differently is kept.

As PostgreSQL reanalyses an invalidated statement, `PlAnalysis` also holds the catalog snapshot and
the `PlanDeps` of the bound statement (relations, views, types and functions). An entry is dropped
when a catalog change since that snapshot touches them or any schema, so the next execution takes
the current setting. `pgarbor_sql::deparse::query::statement_dependencies` collects them.
It covers MERGE, the data changes inside WITH and the query of CREATE TABLE AS; a transition table
counts as its trigger's table, as in PostgreSQL's `extract_query_dependencies`.

The interpreter also keeps the bound form of queries and data changes (`KeptStatement`), which is
good for one catalog snapshot, path and user only. This record decides over it: a statement without
a valid `PlAnalysis` loses its binding too, and both are made anew by the same bind.

`EngineServices::forget_plpgsql_analyses(function)` drops the session's analyses of a routine that
`CREATE OR REPLACE` or `ALTER FUNCTION` rewrote, also when the new definition is identical. Other sessions keep theirs
until the body or a dependency changes.
