# pgarbor-catalog: privileges of built-in schemas

`ExtObject::BuiltinSchemaAcl { oid, acl }` (appended last, persisted encoding) holds `nspacl` of `pg_catalog`,
`information_schema` or `pg_toast` once a GRANT, REVOKE or DROP OWNED changed it. The entry is put over the compiled-in
row when a snapshot is built, so every reader of `CatalogSnapshot::namespace(oid)` sees it. Files without an
entry have the ACLs initdb sets. As in PostgreSQL the stored ACL is never NULL, even where it is the default.

- `CatalogTxn::store_builtin_schema_acl(oid, owner, acl)` is the one writer.
- `CatalogSnapshot::builtin_routines(ns)` lists the compiled-in routines of a schema. `ON ALL FUNCTIONS|PROCEDURES|
  ROUTINES IN SCHEMA` covers them, each with an `ExtObject::BuiltinRoutineAcl`.
- `ON ALL TABLES IN SCHEMA` of a built-in schema is still refused: system relations have no ACL storage.
