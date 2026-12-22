# Function::sql_body text

`sql_body.sql` is now the whole canonical `prosqlbody` as `pg_get_function_sqlbody` prints it: either
`RETURN expr` or `BEGIN ATOMIC\n stmt;\n ...END`. Before, a RETURN body stored only the expression and
BEGIN ATOMIC was refused. The executor runs the body from this text, resolving names by its
`depends_on`. The serialized shape is unchanged.

Renaming a relation or column that a BEGIN ATOMIC body uses is refused (0A000, SQL-45) until the
rewriter can bind statements.
