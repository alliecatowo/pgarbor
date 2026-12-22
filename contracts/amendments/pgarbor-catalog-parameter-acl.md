# Privileges on configuration parameters

`GRANT` and `REVOKE ... ON PARAMETER` store their ACL in `pg_parameter_acl`, which all databases of a
branch share.

* New object kind `ObjKind::ParameterAcl` (key byte `p`) with the value `ParameterAcl { oid, name, acl }`.
  The byte is in `SHARED_KINDS`, so the rows live in the shared tree. A parameter whose ACL equals the
  default (everything to the bootstrap superuser) has no row. Files written before this change have no
  such keys and need no migration.
* New address class `ObjClass::ParameterAcl` (`pg_parameter_acl`, 6243) and ACL kind `AclObject::Parameter`
  (`SET`, `ALTER SYSTEM`).
* New `GrantTarget::Parameter(name)`. The catalog does not know which parameters exist: the executor checks
  a granted name with the new `GucAccess::check_parameter_name`.
* `GucAccess::set_parameter_rights(ParameterRights)`: the settings table no longer decides by itself who is
  a superuser. Callers with a catalog pass the current user's rights before `set` and the `check_*` calls,
  because the user can change inside a statement (`SECURITY DEFINER`, `SET ROLE` in a function).
