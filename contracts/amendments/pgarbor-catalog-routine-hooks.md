# Routine support functions and language validators

- `Function` gains `support` (`pg_proc.prosupport`, 0 when absent from stored rows), with a NORMAL dependency
  on it. Builtin values are in `builtin::proc_support`.
- The planner estimates the rows of a function scan with the support function of the function when it is
  one of `generate_series_*_support` or `array_unnest_support` (under any name), else with `prorows`
  (`pgarbor-plan::func_rows`). Other requests a support function may answer are not made for user functions.
- `BoundCreateFunction` gains `validator`: a language validator that is itself a user function. The executor
  calls it with the OID of the new routine. Builtin validators run in the binder, chosen by the validator of
  the language and not by its handler.
