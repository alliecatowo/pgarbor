# pgarbor-sql: `FuncCallExpr::input_collation`

`FuncCallExpr` gains `input_collation: Oid`, resolved by the binder for `lower`, `upper`, `initcap`
and `casefold` from their arguments (COLLATE clauses, declared column collations, type
collations). It is 0 elsewhere. `pgarbor_types::oids::INDETERMINATE_COLLATION` marks conflicting
implicit collations; the function reports 42P22 when it runs. Stored expressions are re-bound from
text, so nothing new is persisted.
