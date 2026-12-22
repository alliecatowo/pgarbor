# pgarbor-sql: scope of stored text

The text of a view, policy, default, generated column or constraint is bound with `Binder::in_stored_text`.
The WITH queries, range tables and PL/pgSQL variables of the statement that uses it are not visible there.
Code that binds stored text inside a caller's `Binder` must go through it.
