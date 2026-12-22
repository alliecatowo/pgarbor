# w1a-033 — WITHIN GROUP sort order in AggSpec; own-name role references

1. `AggSpec` (pgarbor-types agg/mod.rs, CONTRACT) gains `sort_orders: Vec<SortOrder>`: one
   `{descending, nulls_first}` per WITHIN GROUP column, taken by the executor from the aggregate call's
   bound ORDER BY keys. Empty for every other aggregate. Hypothetical-set aggregates
   (`rank`, `dense_rank`, `percent_rank`, `cume_dist`) use it instead of inferring the order from the
   sorted input; a length mismatch is an internal error.

2. `CreateRoleSpec` (pgarbor-catalog ddl/spec.rs) `in_roles`, `members` and `admins`: OID 0 names the role
   being created. The binder emits it when a CREATE ROLE clause names the new role itself;
   `create_role` substitutes the new OID, so the self-membership check raises 0LP01.
