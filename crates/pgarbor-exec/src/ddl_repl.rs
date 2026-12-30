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
    LogicalChangeKind, LogicalChangeLog, LogicalColumn, LogicalColumnValue, LogicalRelation,
    LogicalReplicaIdentity, LogicalTuple, WalLevel,
};
use pgarbor_core::logical_slots::{
    inspect_branch_origin, CreateSlotOptions, CreateSlotResult, LogicalSlot, LogicalSlotManager,
    DEFAULT_OUTPUT_PLUGINS,
};
use pgarbor_core::SessionHandle;
use pgarbor_types::context::IoCtx;
use pgarbor_types::io as type_io;
use pgarbor_types::Datum;

use crate::context::{ExecContext, GucAccess};
use crate::runtime::Executor;
use crate::sub_apply::{BranchOriginInfo, DisableReason};
use crate::tabledesc::TableDesc;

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

/// Arguments for [`create_logical_replication_slot`].
pub struct CreateLogicalSlotArgs<'a> {
    pub slots: &'a LogicalSlotManager,
    pub change_log: &'a LogicalChangeLog,
    pub engine: &'a Arc<Engine>,
    pub session: &'a SessionHandle,
    pub name: &'a str,
    pub plugin: &'a str,
    pub temporary: bool,
    pub two_phase: bool,
    pub timeout: Option<Duration>,
}

/// Execute SQL `pg_create_logical_replication_slot(name, plugin, temporary, two_phase)`.
pub fn create_logical_replication_slot(
    cx: &ExecContext,
    args: CreateLogicalSlotArgs<'_>,
) -> Result<CreateSlotResult> {
    let wal_level = current_wal_level(cx.se.guc)?;
    let opts = CreateSlotOptions {
        name: args.name.to_owned(),
        plugin: args.plugin.to_owned(),
        temporary: args.temporary,
        two_phase: args.two_phase,
        failover: false,
        export_snapshot: false,
        wal_level,
        allowed_plugins: allowed_output_plugins(cx.se.guc),
    };
    args.slots.create_slot(args.engine, args.session, &opts, args.change_log, args.timeout)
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

/// Lock-free check for whether the engine has any active logical replication slots.
pub(crate) fn has_logical_slots(ex: &mut Executor) -> bool {
    ex.txn().parallel_reader().is_some_and(|txn| txn.engine().has_logical_slots())
}

/// Lock-free check for whether the engine has any active logical replication slots.
pub(crate) fn has_logical_slots_ctx(cx: &ExecContext) -> bool {
    cx.txn.parallel_reader().is_some_and(|txn| txn.engine().has_logical_slots())
}

fn format_logical_tuple(cx: &ExecContext, rel: &pgarbor_catalog::model::Relation, row: &[Datum]) -> Option<LogicalTuple> {
    let io_ctx = IoCtx::new(&cx.se.env, &cx.se.io);
    let mut values = Vec::with_capacity(rel.columns.len());
    for (idx, col) in rel.columns.iter().enumerate() {
        if col.dropped {
            continue;
        }
        let datum = row.get(idx).unwrap_or(&Datum::Null);
        if matches!(datum, Datum::Null) {
            values.push(LogicalColumnValue::Null);
        } else {
            let text = type_io::output(&io_ctx, col.type_id, datum).ok()?;
            values.push(LogicalColumnValue::Text(text));
        }
    }
    Some(LogicalTuple::new(values))
}

fn replica_key_tuple(
    snap: &CatalogSnapshot,
    rel: &pgarbor_catalog::model::Relation,
    full_tuple: &LogicalTuple,
) -> Option<LogicalTuple> {
    let key_attnums: Vec<i16> = snap
        .indexes_of(rel.oid)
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
    if key_attnums.is_empty() {
        return None;
    }
    let mut values = Vec::with_capacity(key_attnums.len());
    let mut live_idx = 0usize;
    for col in &rel.columns {
        if col.dropped {
            continue;
        }
        if key_attnums.contains(&col.attnum)
            && let Some(val) = full_tuple.values.get(live_idx)
        {
            values.push(val.clone());
        }
        live_idx += 1;
    }
    (!values.is_empty()).then_some(LogicalTuple::new(values))
}

/// Record a row INSERT into the engine's pending logical change buffer when a slot exists.
pub(crate) fn record_logical_insert(ex: &mut Executor, td: &TableDesc, row: &[Datum]) {
    if td.oid < 16384 || !has_logical_slots(ex) {
        return;
    }
    let Some(txn) = ex.txn().parallel_reader() else { return };
    let engine = Arc::clone(txn.engine());
    let session_id = txn.session().id;
    let branch = txn.branch();
    let database = txn.database();
    let Some(xid) = txn.xid().map(|x| x.0) else { return };

    let snap = ex.cx.se.env.snapshot();
    let Some(rel) = snap.relation(td.oid) else { return };
    let Some(logical_rel) = logical_relation_from_catalog(snap, td.oid) else { return };
    let Some(new_tuple) = format_logical_tuple(ex.cx, rel, row) else { return };
    engine.record_logical_change(
        session_id,
        branch,
        database,
        xid,
        Some(logical_rel),
        LogicalChangeKind::Insert { rel_id: td.oid, new_tuple },
    );
}

/// Record a row UPDATE into the engine's pending logical change buffer when a slot exists.
pub(crate) fn record_logical_update(
    ex: &mut Executor,
    td: &TableDesc,
    old_row: &[Datum],
    new_row: &[Datum],
) {
    if td.oid < 16384 || !has_logical_slots(ex) {
        return;
    }
    let Some(txn) = ex.txn().parallel_reader() else { return };
    let engine = Arc::clone(txn.engine());
    let session_id = txn.session().id;
    let branch = txn.branch();
    let database = txn.database();
    let Some(xid) = txn.xid().map(|x| x.0) else { return };

    let snap = ex.cx.se.env.snapshot();
    let Some(rel) = snap.relation(td.oid) else { return };
    let Some(logical_rel) = logical_relation_from_catalog(snap, td.oid) else { return };
    let Some(new_tuple) = format_logical_tuple(ex.cx, rel, new_row) else { return };
    let (old_key, old_tuple) = match rel.replica_identity {
        ReplicaIdentity::Full => (None, format_logical_tuple(ex.cx, rel, old_row)),
        ReplicaIdentity::Nothing => (None, None),
        ReplicaIdentity::Default | ReplicaIdentity::Index => {
            let key = format_logical_tuple(ex.cx, rel, old_row)
                .and_then(|t| replica_key_tuple(snap, rel, &t));
            (key, None)
        }
    };
    engine.record_logical_change(
        session_id,
        branch,
        database,
        xid,
        Some(logical_rel),
        LogicalChangeKind::Update {
            rel_id: td.oid,
            old_key,
            old_tuple,
            new_tuple,
        },
    );
}

/// Record a row DELETE into the engine's pending logical change buffer when a slot exists.
pub(crate) fn record_logical_delete(ex: &mut Executor, td: &TableDesc, old_row: &[Datum]) {
    if td.oid < 16384 || !has_logical_slots(ex) {
        return;
    }
    let Some(txn) = ex.txn().parallel_reader() else { return };
    let engine = Arc::clone(txn.engine());
    let session_id = txn.session().id;
    let branch = txn.branch();
    let database = txn.database();
    let Some(xid) = txn.xid().map(|x| x.0) else { return };

    let snap = ex.cx.se.env.snapshot();
    let Some(rel) = snap.relation(td.oid) else { return };
    let Some(logical_rel) = logical_relation_from_catalog(snap, td.oid) else { return };
    let old_full = format_logical_tuple(ex.cx, rel, old_row);
    let (old_key, old_tuple) = match rel.replica_identity {
        ReplicaIdentity::Full => (None, old_full),
        _ => {
            let key = old_full
                .as_ref()
                .and_then(|t| replica_key_tuple(snap, rel, t))
                .or(old_full);
            (key, None)
        }
    };
    engine.record_logical_change(
        session_id,
        branch,
        database,
        xid,
        Some(logical_rel),
        LogicalChangeKind::Delete {
            rel_id: td.oid,
            old_key,
            old_tuple,
        },
    );
}

/// Record TRUNCATE events for user tables whose storage was replaced and are now empty.
pub(crate) fn record_logical_truncate_if_empty(cx: &mut ExecContext, tables: &[Oid]) {
    if !has_logical_slots_ctx(cx) {
        return;
    }
    let Some(txn) = cx.txn.parallel_reader() else { return };
    let engine = Arc::clone(txn.engine());
    let session_id = txn.session().id;
    let branch = txn.branch();
    let database = txn.database();
    let Some(xid) = txn.xid().map(|x| x.0) else { return };

    let snap = cx.se.env.snapshot();
    let mut empty_rels = Vec::new();
    for &oid in tables {
        if oid < 16384 {
            continue;
        }
        let Some(rel) = snap.relation(oid) else { continue };
        if rel.kind != pgarbor_catalog::model::RelKind::Table {
            continue;
        }
        let lo = pgarbor_core::alloc::row_key(oid, 0);
        let hi = pgarbor_core::alloc::row_key(oid, u64::MAX);
        let is_empty = cx
            .txn
            .scan(std::ops::Bound::Included(&lo[..]), std::ops::Bound::Included(&hi[..]))
            .ok()
            .and_then(|mut it| it.next())
            .is_none();
        if is_empty {
            empty_rels.push(oid);
        }
    }
    if empty_rels.is_empty() {
        return;
    }
    for &oid in &empty_rels {
        if let Some(logical_rel) = logical_relation_from_catalog(snap, oid) {
            engine.record_logical_change(
                session_id,
                branch,
                database,
                xid,
                None,
                LogicalChangeKind::Relation(logical_rel),
            );
        }
    }
    engine.record_logical_change(
        session_id,
        branch,
        database,
        xid,
        None,
        LogicalChangeKind::Truncate {
            rel_ids: empty_rels,
            cascade: false,
            restart_identity: false,
        },
    );
}
