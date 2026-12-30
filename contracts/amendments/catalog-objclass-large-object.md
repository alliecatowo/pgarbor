# Amendment catalog-objclass-large-object: `ObjClass::LargeObject`

Status: accepted (Wave 68 Lane H, `SEC-LABEL-KIND`).

## What changes

- Adds `class_oid::PG_LARGEOBJECT = 2613` and `ObjClass::LargeObject` in
  `crates/pgarbor-catalog/src/model/common.rs` (with `classid()` and `from_classid()` mapping
  `ObjClass::LargeObject <-> 2613`).
- `CatalogTxn::description_key_for` accepts `ObjClass::LargeObject` (`objsubid = 0`,
  `classoid = 2613`).
- `CatalogTxn::security_label` handles `ObjClass::LargeObject` by checking existence in
  `crate::large_object` (`42704 large object <oid> does not exist`), ownership via
  `RoleGraph` (`42501 must be owner of large object <oid>`, without the `is_pinned()` check
  since valid large object OIDs may be `< FIRST_NORMAL_OID`), invoking `provider.check` with
  `ObjectAddress::new(ObjClass::LargeObject, oid)`, and writing/removing the label via
  `set_seclabel`.
- `CatalogTxn::unlink_large_object` and `exec::large_object::unlink` clear both descriptions and
  security labels for `(CLASS_ID, oid)` via `clear_descriptions`.
- Exhaustive `ObjClass` matches in `sysfuncs/info.rs`, `describe.rs`, `ownership.rs`, and
  `drop.rs` gain `ObjClass::LargeObject` arms.
