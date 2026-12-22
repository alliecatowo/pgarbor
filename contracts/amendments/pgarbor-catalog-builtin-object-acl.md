# pgarbor-catalog: privileges of built-in languages and tablespaces

`ExtObject::BuiltinObjectAcl { class, oid, acl }` (appended last, persisted encoding) holds `lanacl` of a
built-in language or `spcacl` of `pg_default` / `pg_global` once a GRANT, REVOKE or DROP OWNED changed it.
Files without an entry have the default ACL (NULL).

- `CatalogSnapshot::builtin_object_acl(oid)` reads it; `language(oid)` and `languages()` put it into the
  `Language` they return. `CatalogTxn::store_builtin_object_acl` is the one writer.
- `ddl::ext_language::require_code_in_language` is the check of `CREATE FUNCTION` and `DO`.
- An ACL that a GRANT or REVOKE computed is stored even where it equals the default, for every kind of
  object. Only an empty column ACL and a default parameter ACL are stored as "no ACL".
- `pg_shdepend` lists grants on pinned objects too: PostgreSQL leaves out pinned roles, not pinned objects.
