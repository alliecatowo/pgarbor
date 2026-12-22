# pgarbor-catalog: `SessionInfo::expression_text`

`SessionInfo` gains `expression_text(env, table, stored, pretty)`: the text `pg_get_expr` prints for a stored
expression, laid out in lines and with the names qualified that the current search_path does not find. It takes the
binder, so the engine's session supplies it (`pgarbor_sql::rewrite::expression_text`); the default is the stored text.
`pg_get_expr` and `pg_policies` use it. The catalog columns keep the stored text.
