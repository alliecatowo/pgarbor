# pgarbor-catalog: changed built-in objects

Built-in objects are compiled in. Statements that change one store the change under the object's own OID in
`CatalogData::ext`:

- GRANT and REVOKE on a built-in routine store `ExtObject::BuiltinRoutineAcl { oid, acl }`, a new variant appended
  to the persisted enum. `CatalogSnapshot::builtin_routine_acl(oid)` returns that ACL, or the one initdb sets. The
  executor checks EXECUTE on built-in functions, operators, aggregates and window functions against it, and the
  planner does not fold calls to a routine that has one.
- ALTER COLLATION and ALTER CONVERSION on a built-in object store its whole row. `collation_info`,
  `conversion_info`, `all_collations` and `all_conversions` use the stored row in place of the compiled-in one.
  Readers must not enumerate `builtin::COLLATIONS` directly.

Other built-in object classes still return 0A000 (`CAT-EXT-03`) from ALTER.
