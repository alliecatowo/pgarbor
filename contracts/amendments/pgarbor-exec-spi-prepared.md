# pgarbor-exec: prepared statements from procedural code

`EngineServices` gains `prepared_statement(name)` (parse tree and parameter types) and
`prepare_statement(BoundPrepare)`, so that a DO block or function can run `PREPARE` and
`CREATE TABLE AS EXECUTE`. A statement prepared this way is queued and stored when the running
statement ends, whether it succeeded or not (`PREPARE` is not transactional).
