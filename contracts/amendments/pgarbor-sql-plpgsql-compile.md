# pgarbor-sql: PL/pgSQL compilation

`plpgsql::compile_body` replaces `plpgsql::parse_body`. It takes the catalog and the routine (`plpgsql::Routine`: result shape,
parameters, trigger variables) and resolves variables, labels and types while it parses, as `pl_gram.y` does, so the
first error of a body is PostgreSQL's. `CREATE FUNCTION`, `CREATE PROCEDURE` and `DO` call it when they are bound, with the syntax of every SQL
fragment checked too. The executor calls it again (cached per routine shape and body) for routines created with
`check_function_bodies` off. `PlParseError::report` places the error.
