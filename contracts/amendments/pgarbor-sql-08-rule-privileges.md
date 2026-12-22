# Rule privileges (`checkAsUser`)

PostgreSQL checks the relations a rule names as the owner of the ruled relation, and keeps the
invoking role's checks on what the original statement names.

- `pgarbor_sql::ir::AccessNeeded::check_as` and `TargetTable::check_as`: the role to check instead of
  the current user, set while binding rule conditions and actions.
- `pgarbor_plan::plan::TableRef::check_as`: carried from them; the executor's relation checks use it.
- `pgarbor_sql::ir::BoundRewritten::requires` (`RulePrivilege`): the privileges the replaced statement
  needs on its own target, checked for the invoker before the replacing queries run.

Only privilege checks and row security (chosen when the rule text is bound) use the owner.
`current_user` and function execution stay the invoker's.
