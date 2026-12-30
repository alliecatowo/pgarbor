# Amendment: Built-in Extension Members (`CAT-EXT-08`) & Built-in Role Membership Options (`CAT-10`)

Date: 2026-12-30  
Crates: `pgarbor-catalog`  
Oracle: PostgreSQL 18.7

## Summary

Two `0A000` stubs on built-in catalog objects are replaced with persistent OID-keyed overlay records matching PostgreSQL 18.7 behavior:

1. **`CAT-EXT-08` — `ALTER EXTENSION plpgsql ADD/DROP <object>`**
   - `CatalogTxn::alter_extension_member` now reuses `load_or_materialize_extension(oid)` (shared with `alter_depends_on_extension`) instead of rejecting built-in extensions.
   - Adding or dropping a member on `plpgsql` (OID 13643) persists a materialized `Extension` record under OID 13643 holding `members` and `auto_dependents`.
   - `pg_extension` continues emitting exactly one row for `plpgsql`: `vrel/pg_builtin.rs` emits the built-in row (overlaying `extowner` from any materialized record), and `vrel/pg_ext.rs` skips stored records whose OID matches `builtin::EXTENSIONS`.
   - `depend.rs` emits `DepType::Extension` edges for `members` of the materialized record, and `drop_extensions` cleanly drops `plpgsql` (`DroppedBuiltin(13643)`) along with its added members.

2. **`CAT-10` — Changing options on built-in `pg_auth_members` grants**
   - `GRANT <role> TO <member> WITH ADMIN/INHERIT/SET ...` and `REVOKE ADMIN/INHERIT/SET OPTION FOR <role> FROM <member>` now materialize and persist a `RoleMembership` record using the built-in row's OID (`b.oid`, below `FIRST_NORMAL_OID`) in `CatalogData::memberships`.
   - Every reader of `builtin::AUTH_MEMBERS` overlays `CatalogData::memberships` on top of `builtin::AUTH_MEMBERS` by OID so no duplicate rows or stale edges are emitted:
     - `ddl/role.rs::memberships` (shared helper, `pub(crate)`)
     - `vrel/pg_roles.rs::membership_rows` (serves both `pg_auth_members` and `pg_group`)
     - `vrel/is_core_meta.rs::membership_edges` (serves `applicable_roles` and `administrable_role_authorizations`)
     - `acl.rs::RoleGraph::of` (also gains default built-in predefined-role edges overlaid by persisted rows)
     - `sysfuncs/privs_ops.rs::role_check` (delegates admin check to `ddl::role::is_admin_of_role`)
   - `persist/codec.rs::load_data` loads all `ObjKind::RoleMembership` rows regardless of OID, so materialized built-in membership rows survive `CatalogSnapshot::load(&kv)` unchanged; `persist/meta.rs::oid_seed` clamps up to `FIRST_NORMAL_OID - 1`.
   - `REVOKE <role> FROM <member>` (`RevokeAction::DeleteGrant`) on any built-in membership OID remains `Err(PgError::unimplemented("CAT-10", "revoking a builtin role membership"))`, even after the row has been materialized, so deleting a materialized override can never silently resurrect the default row.
