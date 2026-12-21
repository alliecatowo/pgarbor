# pgarbor-types: casts through user functions

`CastStep::Func` gains `volatility`, and `TypeEnv` gains
`user_cast_function(func) -> Option<(u8, Volatility)>` (argument count and volatility, default `None`).
`resolve_cast` returned a plan for a user cast before, but the plan could only run built-in functions.

A plan stays data: `pgarbor-types` cannot call user functions. The executor walks the plan
(`pgarbor-exec::eval_cast::run_cast`), calls user functions itself and hands every other step back to
`apply_cast`. `cast::record_field_casts` gives it the per-field plans of a record cast. The binder reads
the volatility to reject a non-immutable cast function in an index expression or a generated column.

`TypeName::grammar_text` is PostgreSQL's `TypeNameToString`: the name as the grammar stores it
(`int` is `pg_catalog.int4`, `int4` stays `int4`).
