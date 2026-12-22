# pgarbor-sql: utility statements and routine variables

`binder::plhook::bind_with_hook` gives the hook only to the statements PostgreSQL's parse analysis transforms: queries,
DML, `EXPLAIN`, `CALL`, `CREATE TABLE AS` and `CREATE MATERIALIZED VIEW`. Every other utility statement is bound with no variables and
no `$n`, because PostgreSQL transforms its expressions when it runs. For the same reason `CREATE FUNCTION` of a SQL
function does not bind the utility statements of a quoted body.
