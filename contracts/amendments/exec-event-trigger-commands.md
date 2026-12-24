# pgarbor-exec / pgarbor-catalog / pgarbor-sql: `pg_event_trigger_ddl_commands()`

Replaces the "still 0A000" entry for this function in `pgarbor-catalog-event-triggers.md`.

- `pgarbor-exec::event_commands` derives the listing of a statement from the bound statement and from what
  it did to the catalog. PostgreSQL collects it while it runs the parts of the statement; the order and
  the tags of the parts are the same. Identities are read after the command.
- `DdlOutcome` gains `written` (every object whose row was stored, in order) and `revoked` (objects on which
  DROP OWNED revoked privileges). `CatalogObject::address` and `ExtObject::address` name the object of a row.
- `BoundStatement::Grant` gains `objects`, the kind of object as written. PostgreSQL lists GRANT and REVOKE
  with that kind only, without an object.
- `CreateTableExtra` gains `like_clauses`: what each LIKE clause contributed. The catalog ignores it.
- The elements of CREATE SCHEMA fire no event triggers of their own; they are listed with the schema.
- `in_extension` is true for the statements of an extension's script.

None of these types is stored in a database file.

Still 0A000 (`EXE-35`) inside a trigger for: ALTER EXTENSION UPDATE to another version, REINDEX DATABASE and
SYSTEM. The column `command` is NULL; its type `pg_ddl_command` has no text form.
