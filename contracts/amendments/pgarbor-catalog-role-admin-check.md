# pgarbor-catalog: ADMIN OPTION check for membership changes (pg187-rights-stats)

Reference: PostgreSQL 18.7 (`commands/user.c`, `utils/adt/acl.c`).

The `alter_role` contract (`// CONTRACT` in `ddl/role.rs`) keeps its errors: `permission denied to alter role`
with the ADMIN OPTION detail. The condition changes for `ALTER ROLE ... ADD/DROP` members, and for
`GRANT`/`REVOKE` role checks in `check_membership_authorization`. Both now use `has_admin_privs_of_role`
(ADMIN OPTION reached through inherited privileges, the same search that picks a grantor) instead of
`is_admin_of_role` (any membership path). A role that passes the check always has a grantor, so the
internal error `no possible grantors` is no longer reachable from these paths.
