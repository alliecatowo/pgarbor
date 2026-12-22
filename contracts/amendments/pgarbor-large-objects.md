# Large objects

- `pgarbor_common::SpaceId::LARGE_OBJECTS = 4`: a new key space. Layout is owned by
  `pgarbor_catalog::large_object`; data pages do not take the DDL lock.
- `BoundStatement::LargeObject { oid, change }` and `ExtraStatement::LargeObject` carry
  `ALTER LARGE OBJECT` and `COMMENT ON LARGE OBJECT`.
- `pg_largeobject` and `pg_largeobject_metadata` rows are produced by the executor, which has the
  transaction the catalog's virtual relations do not.

Not provided: `lo_import` / `lo_export` (server files), `GRANT ON LARGE OBJECT` (only owners and
superusers have access), and closing descriptors opened inside a rolled-back PL/pgSQL exception
block. `pgarbor dump` refuses a database that has large objects.
