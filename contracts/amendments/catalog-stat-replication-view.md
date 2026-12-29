# Live `pg_stat_replication` & `pg_stat_get_wal_senders()` (catalog, core, exec, wire)

- Adds `StatReplicationRow` and default `SessionInfo::stat_replication()` in `pgarbor-catalog`.
- Adds default `EngineServices::stat_replication()` in `pgarbor-exec`, forwarded by `ExecSessionInfo`.
- Flips `pg_stat_get_wal_senders` (OID `3099`) to `ImplModule::External`.
- Adds `WalsenderState`, `WalsenderRegistry`, and RAII `WalsenderGuard` in `pgarbor-core::walsender`,
  attached to `Engine::walsenders()`.
- Removes `PG_STAT_REPLICATION` from `vrel/empty_list.inc` and backs it by live walsender state.
