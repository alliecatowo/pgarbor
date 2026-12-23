# pgarbor-catalog / pgarbor-sql: event triggers

- `ObjClass::EventTrigger` (classid 3466) and `ExtObject::EventTrigger(model::ext::EventTrigger)`. The
  persisted variant is appended last, so existing files decode unchanged.
- `ExtStmt` / `ExtDdl` gain create, alter and drop event trigger statements; `ObjectRef` /
  `ExtObjRef` gain `EventTrigger`.
- `pg_event_trigger` is no longer an empty relation.
- `pgarbor-exec` fires triggers around `execute_with_channel`, so SPI and PL/pgSQL DDL fire too.

Still 0A000 (but see `exec-event-trigger-commands.md`): `ON login`, `pg_event_trigger_ddl_commands()`, `pg_event_trigger_dropped_objects()`,
`pg_event_trigger_table_rewrite_oid()` / `_reason()`.

Known difference: `SELECT ... INTO` reports the tag `CREATE TABLE AS` (PG: `SELECT INTO`), because the
bound statement does not record which form was written.
