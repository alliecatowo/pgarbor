# pgarbor-catalog: TOAST table ACLs (`CAT-49`)

`ToastTable` gains two optional, serde-defaulted fields so table-level and column-level `GRANT` /
`REVOKE` on user tables' TOAST tables persist with the owning relation:

- `acl: Option<Acl>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`): `pg_class.relacl`.
- `column_acls: Vec<(i16, Acl)>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`):
  `pg_attribute.attacl` for user (`attnum > 0`) and system (`attnum < 0`) columns.

`Relation::toast_objects` applies both fields onto the synthesized TOAST `Relation`.

`CatalogTxn::update_relation_acl` dispatches TOAST relations as follows:

- System catalogs' TOAST tables (`builtin::system_toasts::system_toast_table`) are persisted via
  `ExtObject::BuiltinRelationAcl`, alongside built-in relations. `snapshot::build` applies those
  rows to system TOAST tables in `idx.regranted`, and both `CatalogSnapshot::relation` and
  `CatalogSnapshot::toast_tables` overlay `idx.regranted` so `pg_class`, `pg_attribute`,
  `has_table_privilege`, `has_column_privilege`, and `grant_resolve` reflect the updated ACLs.
- User tables' TOAST tables are mutated through a synthesized `owner.toast_objects().0` and the
  resulting `acl` and `column_acls` are written back onto `owner.toast`.

`ddl::grant::grant_resolve` removes the `CAT-49` unimplemented gate for `RelKind::Toast`, matching
PostgreSQL 18.7 `ExecGrant_Relation`.
