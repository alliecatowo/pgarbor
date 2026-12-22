# pgarbor-exec: PL/pgSQL analysis settings

PostgreSQL analyses a PL/pgSQL statement once per session and keeps the plan, so
`transform_null_equals` changed afterwards does not affect it. PGArbor may bind a statement again, so
the session remembers the setting of the first analysis.

`EngineServices` gains `plpgsql_analysis(key, search_path: &PlSearchPath) -> Option<bool>` and
`plpgsql_analyzed(key, search_path, transform_null_equals)`, keyed by the new
`PlStatementKey { function, body, arg_types, trigger, site, text }`; like PostgreSQL's function
cache, each set of resolved input types and each trigger is analysed on its own. The second is called only after a successful
analysis. The defaults remember nothing. The session forgets its entries on `DISCARD PLANS` /
`DISCARD ALL` and drops one whose resolved search path differs: `PlSearchPath` is the schemas searched for
relations and the creation schema, so a `$user` path is followed across roles and an equal path
spelled differently is kept.
