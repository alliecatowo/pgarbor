//! Executor-level logical replication slot administration and publication helpers
//! (`docs/design/next-generation.md` §6, R3/R4).
//!
//! Bridges `pgarbor_catalog` publication/subscription objects and `pgarbor_core`'s
//! [`LogicalSlotManager`] / [`LogicalChangeLog`] without creating cross-crate cycles.

use std::sync::Arc;
use std::time::Duration;

use pgarbor_catalog::ddl::ext_spec::ExtDdl;
use pgarbor_catalog::model::ReplicaIdentity;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{BranchId, Oid, PgError, RelId, Result, Severity, SqlState};
use pgarbor_core::engine::Engine;
use pgarbor_core::logical_changes::{
    LogicalChangeLog, LogicalColumn, LogicalRelation, LogicalReplicaIdentity, WalLevel,
};
use pgarbor_core::logical_slots::{
    inspect_branch_origin, CreateSlotOptions, CreateSlotResult, LogicalSlot, LogicalSlotManager,
    DEFAULT_OUTPUT_PLUGINS,
};
use pgarbor_core::SessionHandle;

use crate::context::{ExecContext, GucAccess};
use crate::sub_apply::{BranchOriginInfo, DisableReason};

/// Row representation for `pg_replication_slots` (PostgreSQL 18.7 column set).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationSlotRow {
    pub slot_name: String,
    pub plugin: Option<String>,
    pub slot_type: String,
    pub datoid: Option<Oid>,
    pub temporary: bool,
    pub active: bool,
    pub active_pid: Option<i32>,
    pub xmin: Option<u64>,
    pub catalog_xmin: Option<u64>,
    pub restart_lsn: Option<u64>,
    pub confirmed_flush_lsn: Option<u64>,
    pub wal_status: String,
    pub safe_wal_size: Option<i64>,
    pub two_phase: bool,
    pub conflicting: bool,
    pub invalidation_reason: Option<String>,
    pub failover: bool,
    pub synced: bool,
}

/// Convert a [`LogicalSlot`] into a `pg_replication_slots` row.
pub fn slot_to_row(slot: &LogicalSlot, safe_wal_size: Option<i64>) -> ReplicationSlotRow {
    ReplicationSlotRow {
        slot_name: slot.name.clone(),
        plugin: Some(slot.plugin.clone()),
        slot_type: "logical".to_owned(),
        datoid: Some(slot.database),
        temporary: slot.temporary,
        active: slot.is_active(),
        active_pid: slot.active_pid,
        xmin: None,
        catalog_xmin: Some(slot.catalog_xmin),
        restart_lsn: Some(slot.restart_lsn),
        confirmed_flush_lsn: Some(slot.confirmed_flush_lsn),
        wal_status: slot.wal_status.as_pg_str().to_owned(),
        safe_wal_size,
        two_phase: slot.two_phase,
        conflicting: slot.is_invalidated(),
        invalidation_reason: slot.invalidation.map(|c| c.as_pg_str().to_owned()),
        failover: slot.failover,
        synced: false,
    }
}

/// List all logical replication slots formatted for `pg_replication_slots`.
pub fn list_replication_slots(
    slots: &LogicalSlotManager,
    change_log: &LogicalChangeLog,
    max_slot_wal_keep_size_bytes: i64,
    branch_filter: Option<BranchId>,
) -> Vec<ReplicationSlotRow> {
    slots
        .list_slots(branch_filter)
        .into_iter()
        .map(|slot| {
            let safe_wal_size = if max_slot_wal_keep_size_bytes < 0 || slot.is_invalidated() {
                None
            } else {
                let retained =
                    change_log.retained_bytes_since(slot.branch, slot.database, slot.restart_lsn);
                Some(max_slot_wal_keep_size_bytes.saturating_sub(retained as i64))
            };
            slot_to_row(&slot, safe_wal_size)
        })
        .collect()
}

/// Parse the session `wal_level` GUC, defaulting to `WalLevel::Replica`.
pub fn current_wal_level(guc: &dyn GucAccess) -> Result<WalLevel> {
    match guc.get("wal_level") {
        Some(v) => WalLevel::parse(&v),
        None => Ok(WalLevel::Replica),
    }
}

/// Parse `output_plugin_libraries` GUC into a trimmed plugin allow-list.
pub fn allowed_output_plugins(guc: &dyn GucAccess) -> Vec<String> {
    match guc.get("output_plugin_libraries") {
        Some(list) if !list.trim().is_empty() => list
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => DEFAULT_OUTPUT_PLUGINS.iter().map(|s| (*s).to_owned()).collect(),
    }
}

/// Execute SQL `pg_create_logical_replication_slot(name, plugin, temporary, two_phase)`.
pub fn create_logical_replication_slot(
    cx: &ExecContext,
    slots: &LogicalSlotManager,
    change_log: &LogicalChangeLog,
    engine: &Arc<Engine>,
    session: &SessionHandle,
    name: &str,
    plugin: &str,
    temporary: bool,
    two_phase: bool,
    timeout: Option<Duration>,
) -> Result<CreateSlotResult> {
    let wal_level = current_wal_level(cx.se.guc)?;
    let opts = CreateSlotOptions {
        name: name.to_owned(),
        plugin: plugin.to_owned(),
        temporary,
        two_phase,
        failover: false,
        export_snapshot: false,
        wal_level,
        allowed_plugins: allowed_output_plugins(cx.se.guc),
    };
    slots.create_slot(engine, session, &opts, change_log, timeout)
}

/// Reject SQL `pg_create_physical_replication_slot(...)` with `0A000`.
pub fn reject_physical_replication_slot(name: &str) -> Result<()> {
    Err(PgError::unimplemented(
        "REPL-PHYSICAL",
        format!("physical replication slot \"{name}\" is not supported"),
    ))
}

/// Execute SQL `pg_drop_replication_slot(name)`.
pub fn drop_replication_slot(
    slots: &LogicalSlotManager,
    name: &str,
    session: &SessionHandle,
) -> Result<()> {
    slots.drop_slot(name, Some(session.id())).map(|_| ())
}

/// Return PostgreSQL's warning when `CREATE PUBLICATION` runs with `wal_level != logical`.
pub fn publication_wal_level_warning(guc: &dyn GucAccess) -> Option<PgError> {
    if guc.get("wal_level").as_deref() == Some("logical") {
        return None;
    }
    Some(
        PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "\"wal_level\" is insufficient to publish logical changes",
        )
        .with_hint("Set \"wal_level\" to \"logical\" before creating subscriptions.")
        .with_severity(Severity::Warning),
    )
}

/// Inspect a branch on `engine` and construct [`BranchOriginInfo`] for apply-worker gating.
pub fn branch_origin_info(
    engine: &Engine,
    branch: BranchId,
    expected_db_uuid: Option<[u8; 16]>,
) -> Result<BranchOriginInfo> {
    let status = inspect_branch_origin(engine, branch)?;
    Ok(BranchOriginInfo::from_status(status, expected_db_uuid))
}

/// Determine whether a subscription's apply worker may be enabled on `branch_info`.
///
/// On copied or forked branches, returns `(false, Some(reason))` regardless of `requested_enabled`.
pub fn resolve_subscription_enabled(
    branch_info: &BranchOriginInfo,
    requested_enabled: bool,
) -> (bool, Option<DisableReason>) {
    if let Some(reason) = branch_info.should_disable_apply() {
        return (false, Some(reason));
    }
    (requested_enabled, None)
}

/// Validate publication/subscription DDL against `wal_level` and branch copy/fork status.
pub fn check_repl_ddl_policy(
    cx: &ExecContext,
    stmt: &ExtDdl,
    branch_info: &BranchOriginInfo,
) -> Result<Option<PgError>> {
    match stmt {
        ExtDdl::CreatePublication { .. } => Ok(publication_wal_level_warning(cx.se.guc)),
        ExtDdl::CreateSubscription { .. } | ExtDdl::AlterSubscription { .. } => {
            if let Some(reason) = branch_info.should_disable_apply() {
                let warning = PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!(
                        "subscription apply worker automatically disabled on {}",
                        reason.as_str()
                    ),
                )
                .with_hint("Apply workers never run on copied or forked branches.")
                .with_severity(Severity::Warning);
                return Ok(Some(warning));
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// DML operation kind checked against publication definitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PubDmlKind {
    Insert,
    Update,
    Delete,
    Truncate,
}

/// Return true if any publication in `snap` publishes `kind` on `rel_oid`.
pub fn publication_matches_dml(snap: &CatalogSnapshot, rel_oid: RelId, kind: PubDmlKind) -> bool {
    let publications = snap.publications();
    if publications.is_empty() {
        return false;
    }
    let Some(rel) = snap.relation(rel_oid) else {
        return false;
    };
    let members = snap.publication_rels();
    let schemas = snap.publication_schemas();
    for publication in publications {
        let publishes_op = match kind {
            PubDmlKind::Insert => publication.insert,
            PubDmlKind::Update => publication.update,
            PubDmlKind::Delete => publication.delete,
            PubDmlKind::Truncate => publication.truncate,
        };
        if !publishes_op {
            continue;
        }
        if publication.all_tables
            || members.iter().any(|m| m.publication == publication.oid && m.relid == rel_oid)
            || schemas.iter().any(|s| s.publication == publication.oid && s.schema == rel.namespace)
        {
            return true;
        }
    }
    false
}

/// Build a [`LogicalRelation`] schema message snapshot from the catalog for `rel_oid`.
pub fn logical_relation_from_catalog(snap: &CatalogSnapshot, rel_oid: RelId) -> Option<LogicalRelation> {
    let rel = snap.relation(rel_oid)?;
    let ns_name = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or("");
    let wire_ns = if ns_name == "pg_catalog" { "" } else { ns_name };
    let replica_identity = match rel.replica_identity {
        ReplicaIdentity::Default => LogicalReplicaIdentity::Default,
        ReplicaIdentity::Nothing => LogicalReplicaIdentity::Nothing,
        ReplicaIdentity::Full => LogicalReplicaIdentity::Full,
        ReplicaIdentity::Index => LogicalReplicaIdentity::Index,
    };
    let key_cols: Vec<i16> = snap
        .indexes_of(rel_oid)
        .into_iter()
        .find(|idx| match rel.replica_identity {
            ReplicaIdentity::Default => idx.primary && idx.valid && idx.immediate,
            ReplicaIdentity::Index => idx.replident,
            ReplicaIdentity::Nothing | ReplicaIdentity::Full => false,
        })
        .map(|idx| {
            idx.keys[..usize::from(idx.n_key_columns).min(idx.keys.len())]
                .iter()
                .filter_map(|k| k.column)
                .collect()
        })
        .unwrap_or_default();
    let columns = rel
        .columns
        .iter()
        .map(|c| LogicalColumn {
            attnum: c.attnum,
            name: c.name.clone(),
            type_oid: c.type_id.oid,
            type_mod: c.type_id.typmod,
            is_key: replica_identity == LogicalReplicaIdentity::Full || key_cols.contains(&c.attnum),
            dropped: c.dropped,
        })
        .collect();
    Some(LogicalRelation {
        rel_id: rel.oid,
        namespace: wire_ns.to_owned(),
        name: rel.name.clone(),
        replica_identity,
        columns,
    })
}
