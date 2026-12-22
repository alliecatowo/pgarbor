# Amendment: ALTER DEFAULT PRIVILEGES is parsed and validated (pgarbor-sql)

Status: applied with w1a-027.

## Change

- `extra_stmt::ExtraStatement` gains `AlterDefaultPrivileges(AlterDefaultPrivileges)`. The new
  `AlterDefaultPrivileges` struct and `DefaultAclObject` enum carry the parsed `FOR ROLE`, `IN SCHEMA`,
  privilege list (or `ALL`), column-list presence, `ON` target, grantees, `WITH GRANT OPTION`,
  `GRANT OPTION FOR` and `CASCADE` clauses.
- `parser_extra` routes `ALTER DEFAULT PRIVILEGES` to that variant instead of `Unsupported`.
- `binder::ddl_grant::bind_alter_default_privileges` reports the PG errors for the statement in PG's
  order (unknown privilege name 42601, role and grantee 42704, column list and privilege per object
  kind 0LP01, schema 3F000, `IN SCHEMA` with SCHEMAS or LARGE OBJECTS 0LP01, grant option for PUBLIC
  0LP01). A statement that passes is reported as 0A000 `ALTER DEFAULT PRIVILEGES is not supported`.

## Not changed

No `pg_default_acl` rows are stored, and CREATE-time defaults are not applied. Valid statements still
return 0A000 until the default ACL catalog exists.
