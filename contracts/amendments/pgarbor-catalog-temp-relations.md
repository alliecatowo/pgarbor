# pgarbor-catalog: temporary relations

- Each session has a temporary namespace `pg_temp_<pid>` with the fixed OID
  `TEMP_NAMESPACE_BASE + pid` (0x8000_0000 up). `CatalogEnv::with_temp_namespace` names it before
  it exists; the first temporary object creates it (`CatalogTxn::ensure_temp_namespace`).
- File format: `Relation` gains `on_commit` (`#[serde(default)]`, so older rows still decode).
  PostgreSQL keeps this in backend memory; storing it makes rollback and savepoints apply to it.
- Function and operator lookup skip the temporary namespace (`ResolvedSearchPath::routine_path`).
- Temporary objects are dropped by `DISCARD TEMP`, `DISCARD ALL` and session end. A session also
  removes, when it starts, what a dead process left under its backend id on its branch.
- Known limits: cleanup covers only the session's current branch; a read-only transaction cannot
  write to temporary tables (PostgreSQL can).
