# pgarbor-sql: CREATE TABLE AS EXECUTE

`RawStatement` gains `ctas_execute: Option<Box<Statement>>`. For `CREATE TABLE ... AS EXECUTE name(args)`
the parser stores the `EXECUTE` there and parses the CREATE TABLE over a placeholder query. The session
replaces the placeholder with the prepared statement's query before binding
(`ctas_execute_parts`, `with_query_of`). `bind` itself refuses such a statement with 0A000, so it
cannot run over the placeholder.
