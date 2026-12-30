# catalog-builtin-operator-links: commutator and negator links on built-in operators

- catalog: A built-in operator (`oid < FIRST_NORMAL_OID`) whose compiled-in `oprcom` or `oprnegate`
  is `0` may be linked as the commutator or negator of a user operator (`CREATE OPERATOR` /
  `ALTER OPERATOR`, matching PostgreSQL 18.7 `catalog/pg_operator.c` `OperatorCreate` and
  `UpdateOperatorLinks`).
- Adds `BuiltinOperatorLink { oid: Oid, commutator: Oid, negator: Oid }` to
  `pgarbor_catalog::model::ext`, where `0` means "keep the compiled-in default".
- Appends `ExtObject::BuiltinOperatorLink(BuiltinOperatorLink)` as the **last** variant of
  `ExtObject` (after `DependEdits`) to preserve the persisted serde variant indices. It is keyed
  under the built-in operator's OID in `ObjKind::Ext`.
- `ExtObject::oid()` returns `l.oid`; `ExtObject::address()` returns `None` (it is a link overlay
  on a pinned built-in operator, not a standalone catalog object).
- `CatalogSnapshot` exposes `builtin_operator_link(oid)` and `builtin_operator_links()`.
- `CatalogEnv::operator_info` and `operators_in_ns` (and therefore `operator_candidates`,
  `lookup_operator`, and `operator_in_namespace`) overlay non-zero `commutator` and `negator`
  fields onto built-in operator entries.
- `PgOperator::scan_stream` overlays non-zero `oprcom` and `oprnegate` fields when emitting
  built-in `pg_operator` rows.
- `CatalogTxn::operator_upd`:
  - Resolves conflict (`42P13`) and return-type (`42P13`) checks against the effective
    `OperInfo` (including any existing `BuiltinOperatorLink`).
  - Requires ownership of the built-in operator (bootstrap superuser `10`; superusers pass,
    non-superusers get `42501 must be owner of operator ...`).
  - Persists the updated `BuiltinOperatorLink` (preserving the other field when both commutator
    and negator are linked).
  - Closes `CAT-EXT-01` (0 remaining occurrences repo-wide).
- `CatalogTxn::drop_ext_object` (when dropping an `ObjClass::Operator`) clears matching
  `commutator` / `negator` fields in any `BuiltinOperatorLink` entries and removes the
  `ObjKind::Ext` record when both fields return to `0`.
