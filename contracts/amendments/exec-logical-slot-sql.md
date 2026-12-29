# Amendment: `exec-logical-slot-sql`

**Date:** 2026-12-29
**Crates:** `pgarbor-exec`, `pgarbor`
**Related:** `#190` (`pg_create_logical_replication_slot()`, `pg_drop_replication_slot()`)

## Summary

Adds default-`0A000` `EngineServices::create_logical_replication_slot` and
`EngineServices::drop_replication_slot` trait methods using primitive arguments so the executor's
`session_fns` dispatcher can invoke `pgarbor_core::logical_slots::LogicalSlotManager` via
`SessionServices` without self-referential `ExecContext` borrows.

## Compatibility

Purely additive; existing `EngineServices` implementors compile unchanged and return `TYP-42`
(`0A000`) until overridden.
