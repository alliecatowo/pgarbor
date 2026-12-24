# sql / plan / exec: SQL functions inlined by the planner

* `PlanContext::functions` (`FunctionInlining`) is new. With it, simplification replaces a call of a SQL function by
  the function's body where PostgreSQL does (`inline_function`): `pgarbor_sql::binder::inline` decides from the bound
  body, `pgarbor_plan::inline` from the arguments. `Default::default()` leaves every call to the executor.
* `PlanDeps::functions` also has the functions whose bodies are in the plan.
* A strict user function with a NULL constant argument is NULL without a call. An IMMUTABLE function of constants is
  computed while planning if its body can be; an error then has the context `statement 1`.
* An analysis error of any single-statement body is reported `during inlining`, not only of one that starts with
  SELECT.
* A call that has a collation other than the default, or a body that names one, is not inlined.
