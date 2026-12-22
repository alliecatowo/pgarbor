# pgarbor-sql: row-security checks of existing rows

`ir::WcoKind` gains `RlsMergeUpdate`, `RlsMergeDelete` and `RlsConflict`: USING quals evaluated on the
existing row before MERGE UPDATE/DELETE or ON CONFLICT DO UPDATE changes it (42501, "(USING
expression)"). `pgarbor-exec` `constraints::enforce` / `check_rls_wco` take the `WcoKind` of the write
being done, because one MERGE or upsert statement carries both INSERT and UPDATE checks.
`MERGE` now fills `BoundMerge::target_quals` (SELECT policies). `COPY t TO` on a table under row
security binds to `CopyTarget::Query`; `COPY t FROM` raises 0A000.
