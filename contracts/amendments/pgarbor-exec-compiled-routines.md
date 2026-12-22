# pgarbor-exec: `EngineServices::compiled_routines`

`compiled_routines()` returns the session's `plpgsql::compiled::CompiledRoutines`: the name each PL/pgSQL
routine had when the session compiled it, which CONTEXT lines keep using until the routine changes
(PostgreSQL's `fn_signature`). It defaults to `None` for adapters without a session: names are then
worked out on every call.
