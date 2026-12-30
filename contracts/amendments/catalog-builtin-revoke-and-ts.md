# Amendment: Built-in Role Membership Revoke (`CAT-10`) & Built-in Text Search Alteration (`CAT-EXT-TS`)

Date: 2026-12-30  
Crates: `pgarbor-catalog`  
Oracle: PostgreSQL 18.7

## Summary

Updates `catalog-builtin-membership-options.md` and closes the remaining `addr.is_pinned()` refusals on built-in text search objects:

1. **`CAT-10` — Full `REVOKE` of built-in `pg_auth_members` grants**
   - `CatalogTxn::del_role_mems` removes the `CAT-10` `0A000` refusal on `RevokeAction::DeleteGrant` for built-in membership OIDs (`10308`, `10309`, `10310`).
   - `RoleMembership` gains `#[serde(default, skip_serializing_if = "std::ops::Not::not")] pub dropped: bool` (backward-compatible with self-describing `PB1` and JSON formats).
   - Deleting a built-in grant persists `RoleMembership { dropped: true, .. }` under its built-in OID in cluster-shared `ObjKind::RoleMembership` (`b'm'`), so the compiled-in row is suppressed across **all** databases without cross-DB divergence or silent resurrection of default rows after overriding options.
   - `ddl/role.rs::memberships`, `ddl/role.rs::add_role_mems`, `ddl/role.rs::drop_role`, and `vrel/pg_roles.rs::membership_rows` filter out `dropped` tombstones. Re-granting after revocation allocates a fresh normal OID (`>= FIRST_NORMAL_OID`) with no duplicate row.
   - Because tombstones live in `CatalogData::memberships`, `invalidation::diff` sets `inv.roles = true` and `apply.rs` formats branch diffs using the membership label automatically.

2. **`CAT-EXT-TS` — Altering built-in text search objects**
   - `ext_opclass.rs::store_builtin_row` materializes built-in `TsConfig`, `TsDictionary`, `TsParser`, and `TsTemplate` rows under their own OIDs.
   - `ext_opclass.rs::alter_ext_generic` checks destination schema `CREATE` privilege before the `superuser_only` check for unmaterialized `TsParser`/`TsTemplate` `SET SCHEMA`.
   - `ddl/text_search.rs` overlays `data.ext` ahead of compiled-in rows in `*_by_oid` and filters materialized OIDs from `ts_configs`/`ts_dicts`/`ts_parsers`/`ts_templates`; `ts_config_in_namespace` scans `self.ts_configs()`.
   - The four `addr.is_pinned()` refusals in `ddl/text_search_ddl.rs` are removed; the custom C lexize/parser callback refusals remain `0A000`.
