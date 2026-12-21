# AIW-256 · Transactional BEFORE ROW triggers

Status: Proposed for independent verification. This amendment describes the existing AIW-256 implementation and updates the trigger scope in the SQL, catalog, and executor contracts.

## SQL interface

```sql
CREATE TRIGGER name BEFORE event [ OR event ... ] ON table_name
    FOR [ EACH ] ROW EXECUTE { FUNCTION | PROCEDURE } routine_name();

DROP TRIGGER [ IF EXISTS ] name ON table_name [ RESTRICT ];
```

The supported events are `INSERT`, `UPDATE`, and `DELETE`. Repeated events return SQLSTATE `42601`. Trigger names use normal identifier folding, quoting, and truncation. Names are unqualified and unique per table. Table and routine references use normal name resolution. The binder resolves an exact zero-input-argument routine by search-path precedence. Missing routines return `42883`, and a result type other than `trigger` (OID 2279) returns `42P17`. The legacy `EXECUTE PROCEDURE` spelling still resolves a function.

The parser classifies the existing CREATE and DROP trigger ASTs as handled. `BoundStatement::CreateTrigger(Trigger)` carries the relation and routine OIDs, normalized name, and event list with a placeholder trigger OID of zero. `BoundStatement::DropTrigger { relation: Option<Oid>, table: String, name: String, if_exists: bool }` carries the resolved relation OID where available and the table spelling for diagnostics. The command tags are `CREATE TRIGGER` and `DROP TRIGGER`.

Creation requires a catalog-backed ordinary table outside partitioning and inheritance, with no generated columns. The routine must be a stored, non-set-returning PL/pgSQL function with no declared arguments, `SECURITY INVOKER`, and no routine-local settings. Creation checks `TRIGGER` on the table and `EXECUTE` on the function. A duplicate table/name pair returns `42710`. Drop checks relation ownership. A missing trigger returns `42704`. With `IF EXISTS`, a missing trigger or relation produces a notice and the command succeeds.

## Catalog and format compatibility

`pgarbor_catalog::model::object::Trigger` stores `oid`, `relation`, and `function` as OIDs, `name` as a string, and `events` as a vector of `TriggerEvent`. Serde encodes the event variants as the JSON strings `"Insert"`, `"Update"`, and `"Delete"`. The subset has fixed BEFORE, ROW, and origin-enabled semantics, so the persisted record carries no timing, level, or enablement fields.

`CatalogObject::Trigger` and `ObjKind::Trigger` add an OID-keyed object to catalog space 1. Its nine-byte key is `[00 00 00 01] [b'g'] [oid u32 BE]`. The value uses the existing `0x01` format byte followed by the JSON serialization of the trigger record. The loader checks the key/value OID match through the existing catalog codec. `CatalogData::triggers` is keyed by trigger OID and participates in catalog OID accounting.

Existing row layouts, the row format byte, and the bootstrap format marker are unchanged. A trigger-aware reader can load catalogs written before this amendment with an empty trigger map and no migration. A reader that predates the new kind rejects a visible `b'g'` key as an invalid catalog key with `XX001`. Compatibility with such readers therefore ends when their catalog view contains a trigger row. The normal catalog version counter and stamp track DDL changes independently of the on-disk format version.

`pg_catalog.pg_trigger` exposes user trigger rows with the trigger, relation, and function OIDs, trigger name, enabled mode `O`, and the PostgreSQL ROW, BEFORE, and event bits in `tgtype`. The producer emits zero arguments, an empty column vector, and no condition or transition table names. `pg_class.relhastriggers` reflects whether a stored user trigger currently exists for the table. The dependency graph records an automatic dependency on the table and a normal dependency on the function. Dropping the table removes its triggers. A referenced function cannot be dropped with RESTRICT while a trigger depends on it. Dropping the function with CASCADE removes those triggers.

## Transactions and firing

CREATE takes a `ShareRowExclusive` relation lock and DROP takes an `AccessExclusive` relation lock when the target exists. Both use the shared catalog DDL transaction path. Trigger records use the normal catalog snapshot, version, and rollback mechanisms. Trigger body SQL runs in the calling transaction, so its transactional writes roll back with the caller.

The executor invokes matching triggers before the row change for ordinary INSERT, UPDATE, and DELETE. COPY FROM invokes INSERT triggers after its row filter. On INSERT, firing precedes the ON CONFLICT decision. UPDATE fires after locking and rechecking the row and constructing the proposed image. It uses a conservative row lock and treats the modified columns as unknown for index maintenance when an UPDATE trigger is present.

Triggers run in ascending trigger-name order. Each sees the original `OLD` tuple and the current proposed `NEW` tuple where applicable. The absent tuple is null. Tuple values use the table's composite row type and omit dropped attributes. PL/pgSQL receives `TG_NAME`, `TG_WHEN`, `TG_LEVEL`, `TG_OP`, `TG_RELID`, `TG_RELNAME`, `TG_TABLE_NAME`, `TG_TABLE_SCHEMA`, zero `TG_NARGS`, null `TG_ARGV`, and the normal `FOUND` variable. `pg_trigger_depth()` counts active row trigger calls. Origin-enabled triggers are skipped under `session_replication_role = replica`. Volatile bodies use the current transaction view and the caller's read view is restored on return.

A null return suppresses the row change and stops firing later triggers for that row. A non-null record of the table's row type replaces the proposed INSERT or UPDATE image before storage checks and is visible to later triggers and RETURNING. On DELETE, a valid non-null return lets the deletion proceed using the original row. Reaching the end without a return value produces `2F005`, and a non-record scalar return produces `42804`.

## Unsupported behavior and verification

The subset rejects unsupported trigger definitions with `0A000`. It excludes AFTER and INSTEAD OF timing, statement-level and constraint triggers, TRUNCATE, UPDATE OF, WHEN, transition tables, trigger arguments, CREATE OR REPLACE, and DROP TRIGGER CASCADE. Trigger rename and enable/disable DDL, built-in trigger functions, internal foreign-key trigger catalog rows, and information-schema trigger introspection are outside this amendment. A record return of another row type is unsupported. UPDATE triggers reached through indirect UPDATE paths, including ON CONFLICT DO UPDATE, and INSERT trigger execution on partition-routed or partition-movement paths remain unsupported.

Three focused embedded Rust tests cover row rewriting and suppression, CREATE and DROP rollback, name order, catalog projection, trigger-body write rollback, duplicate names, unsupported definitions, and table and routine drop dependencies. The implementation stage passed the offline `cargo check -p pgarbor` and 1,210 library tests across `pgarbor`, `pgarbor-sql`, `pgarbor-catalog`, and `pgarbor-exec`. Embedded checks of the unchanged `triggers.before-row-modifies-new` and `triggers.before-row-null-skips-row` recordings matched command tags and result rows. The wire differential run did not start because the offline cache lacked the locked `psycopg-binary` wheel.

Independent verification still needs to establish full-corpus gains without regressions, check severe outcomes, and perform local Git integration. This documentation step does not rerun builds or tests.
