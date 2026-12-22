# pgarbor-exec: PL/pgSQL analysis settings

PostgreSQL analyses a PL/pgSQL statement once per session and keeps the plan, so
`transform_null_equals` changed afterwards does not affect it. PGArbor binds each execution, so
the session remembers the setting of the first analysis.

`EngineServices` gains `plpgsql_transform_null_equals(key, search_path, current) -> bool`, keyed by
the new `PlStatementKey { function, body, site, text }`. The default returns `current`. The session
forgets its entries on `DISCARD PLANS` / `DISCARD ALL` and replaces one whose `search_path` differs.
