# Amendment: `catalog-replication-slots-view`

**Date:** 2026-12-29
**Crates:** `pgarbor-catalog`, `pgarbor-exec`, `pgarbor`
**Related:** `#190` (`pg_catalog.pg_replication_slots`, `pg_get_replication_slots()`)

## Summary

Adds an additive, backward-compatible `ReplicationSlotRow` struct and default-empty
`SessionInfo::replication_slots(&self)` / `EngineServices::replication_slots(&self)` trait methods
so `pg_catalog.pg_replication_slots` and `pg_catalog.pg_get_replication_slots()` can serve live
logical replication slots from `pgarbor_core::logical_slots::LogicalSlotManager` without adding
cross-crate dependencies between `pgarbor-catalog` and `pgarbor-core`.

## Contract Changes

1. `pgarbor_catalog::session::ReplicationSlotRow`: mirrors the 20 output columns of PostgreSQL 18.7
   `pg_get_replication_slots()` (`slot_name`, `plugin`, `slot_type`, `datoid`, `temporary`,
   `active`, `active_pid`, `xmin`, `catalog_xmin`, `restart_lsn`, `confirmed_flush_lsn`,
   `wal_status`, `safe_wal_size`, `two_phase`, `two_phase_at`, `inactive_since`, `conflicting`,
   `invalidation_reason`, `failover`, `synced`).
2. `pgarbor_catalog::session::SessionInfo::replication_slots(&self) -> Result<Vec<ReplicationSlotRow>>`:
   defaults to `Ok(Vec::new())`.
3. `pgarbor_exec::context::EngineServices::replication_slots(&self) -> Result<Vec<ReplicationSlotRow>>`:
   defaults to `Ok(Vec::new())`.

## Compatibility

Purely additive; existing implementors of `SessionInfo` and `EngineServices` compile unchanged and
continue returning zero rows until wired.
