# pgarbor-exec: PL/pgSQL analysis settings

PostgreSQL analyses a PL/pgSQL statement once per session and keeps the plan, so
`transform_null_equals` changed afterwards does not affect it. PGArbor binds each execution, so
the session remembers the setting of the first analysis.

`EngineServices` gains `plpgsql_analysis(key, search_path) -> Option<bool>` and
`plpgsql_analyzed(key, search_path, transform_null_equals)`, keyed by the new
`PlStatementKey { function, body, site, text }`. The second is called only after a successful
analysis. The defaults remember nothing. The session forgets its entries on `DISCARD PLANS` /
`DISCARD ALL` and drops one whose `search_path` differs.
