# pgarbor-exec: EXECUTE at the start of a plan, `lastval` with its sequence

- `execute_plan` checks EXECUTE on `plan.deps.functions` for the current user before the first row, as PostgreSQL does
  when it initializes a plan; a call still checks on its first use where no plan was started for it.
- `TxnAccess::seq_lastval` returns the sequence with the value, so `lastval()` can check the rights on it.
