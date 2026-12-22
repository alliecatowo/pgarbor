# pgarbor-catalog: privileges of types without a stored row

`ExtObject::TypeAcl { oid, acl }` (appended last, persisted encoding) holds `typacl` of a built-in type or of a
relation's row type, composite types included. Types with a stored `TypeObj` keep their ACL there. There is no entry
while the ACL is the default, and the entry of a row type is removed with its relation.

- `CatalogSnapshot::privilege_type(oid)`: the type whose ACL governs `oid` (array to element, multirange to range).
- `CatalogSnapshot::type_owner_acl(oid)`: owner and ACL of any type.
- `CatalogTxn::store_type_acl(oid, acl)`: the one writer.
- `CatalogTxn::require_type_usage(oid)` names the type as `format_type` does and is called by every statement that
  builds a type into a new object.
