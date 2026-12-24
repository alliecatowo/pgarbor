# sqltext-2: EXPLAIN option errors are raised when the statement runs

CONTRACT change: `BoundExplain` (pgarbor-sql `ir/stmt.rs`) gains `option_error: Option<PgError>`.

Why: PG checks the EXPLAIN option list in `ExplainQuery` (`explain_state.c` `ParseExplainOptionList`), when the
utility runs, after `transformExplainStmt` has analyzed the body. Ours checked it while binding, so a bad list
was raised at bind time. Inside a PL/pgSQL `EXECUTE` that put a `SQL statement "explain ..."` line into the
CONTEXT, which PG does not print for a cursor (`FOR ... IN EXECUTE`).

Behavior:
* The binder analyzes the body first. If the body fails, that error is returned as before.
* If the body binds, a bad option list is kept in `option_error` and returned by `exec_explain` before anything
  is planned or run. A `GENERIC_PLAN` list still binds the body with unbound parameters.
* `EXPLAIN EXECUTE` with a bad list fails at once, before the prepared statement or its arguments are looked at.
* A bad `GENERIC_PLAN` value fails in the binder, as PG reads that option during analysis.
* The Parse/Describe of a bad option list no longer fails; only the execution does (as in PG).
