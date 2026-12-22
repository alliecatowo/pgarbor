# Owner change checks and aggregate ownership wording

- `alter_function_owner` (ALTER FUNCTION / PROCEDURE / AGGREGATE ... OWNER TO) requires `SET ROLE`
  capability, not membership: a non-superuser without a SET-ROLE path to the new owner gets 42501
  `must be able to SET ROLE "role"`. Matches PG 16+ `AlterFunctionOwner_internal`.
  `must be member of role` stays for REASSIGN OWNED.
- Ownership errors for `pg_proc` rows of kind aggregate are worded `function`, as PG reports them
  (for example `must be owner of function agg` from ALTER AGGREGATE ... RENAME TO).
