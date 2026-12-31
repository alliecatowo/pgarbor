//! Logical replication subscriber apply worker (`docs/design/next-generation.md` §6, R4).
//!
//! Applies decoded `pgoutput` transactions (or in-process `LogicalCommitRecord`s) directly into
//! a local database through [`ExecContext`], with:
//! - Loop-free origin tracking (`OriginFilter`, self-origin skipping, and replication origin
//!   stamping on applied transactions so bidirectional peers never bounce changes back).
//! - Automatic disabling on copied or forked branches (`has_parent`, `ExportOrigin`, or container
//!   `db_uuid` mismatch) — apply workers never run on a copied branch.
//! - Monotonic `last_applied_lsn` and `skip_lsn` handling.

use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::model::ReplicaIdentity;
use pgarbor_core::logical_changes::{
    LogicalChangeKind, LogicalColumnValue, LogicalCommitRecord, LogicalReplicaIdentity, OriginFilter,
};
use pgarbor_core::logical_slots::BranchOriginStatus;
use pgarbor_common::{Oid, PgError, Result, SqlState};
pub use pgarbor_common::sync_standby_syntax::DebugLogicalReplStreaming;
use pgarbor_types::compare::not_distinct;
use pgarbor_types::{io, Datum};

use crate::context::ExecContext;
use crate::index_maint;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};

/// Logical replication worker concurrency limits (PostgreSQL 18.7 defaults).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubscriptionWorkerLimits {
    pub max_logical_replication_workers: usize,
    pub max_sync_workers_per_subscription: usize,
    pub max_parallel_apply_workers_per_subscription: usize,
    pub debug_logical_replication_streaming: DebugLogicalReplStreaming,
}

impl Default for SubscriptionWorkerLimits {
    fn default() -> Self {
        Self {
            max_logical_replication_workers: 4,
            max_sync_workers_per_subscription: 2,
            max_parallel_apply_workers_per_subscription: 2,
            debug_logical_replication_streaming: DebugLogicalReplStreaming::Buffered,
        }
    }
}

impl SubscriptionWorkerLimits {
    /// Parse worker limits from a GUC lookup function (PostgreSQL 18.7 bounds and defaults).
    pub fn from_guc_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let mut limits = Self::default();
        if let Some(v) = lookup("max_logical_replication_workers").and_then(|s| s.trim().parse::<usize>().ok()) {
            limits.max_logical_replication_workers = v.min(262_143);
        }
        if let Some(v) = lookup("max_sync_workers_per_subscription").and_then(|s| s.trim().parse::<usize>().ok()) {
            limits.max_sync_workers_per_subscription = v.min(262_143);
        }
        if let Some(v) = lookup("max_parallel_apply_workers_per_subscription").and_then(|s| s.trim().parse::<usize>().ok()) {
            limits.max_parallel_apply_workers_per_subscription = v.min(1_024);
        }
        if let Some(v) = lookup("debug_logical_replication_streaming").and_then(|s| DebugLogicalReplStreaming::parse(&s).ok()) {
            limits.debug_logical_replication_streaming = v;
        }
        limits
    }

    /// True when `debug_logical_replication_streaming` is set to `immediate`.
    pub const fn should_stream_immediately(&self) -> bool {
        self.debug_logical_replication_streaming.is_immediate()
    }

    /// Effective concurrent table sync workers for `table_count` tables.
    pub fn effective_sync_workers(&self, table_count: usize) -> usize {
        if table_count == 0 || self.max_logical_replication_workers == 0 || self.max_sync_workers_per_subscription == 0 {
            return 0;
        }
        self.max_sync_workers_per_subscription.min(self.max_logical_replication_workers).min(table_count)
    }

    /// Effective parallel apply workers when `parallel_streaming` is enabled.
    pub fn effective_parallel_apply_workers(&self, parallel_streaming: bool) -> usize {
        if !parallel_streaming || self.max_logical_replication_workers == 0 || self.max_parallel_apply_workers_per_subscription == 0 {
            return 0;
        }
        self.max_parallel_apply_workers_per_subscription.min(self.max_logical_replication_workers)
    }
}

/// Why a subscription apply worker was automatically disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisableReason {
    /// Branch has a parent (`BranchRecord::parent.is_some()`).
    ForkedBranch,
    /// Container directory carries an `ExportOrigin` marker (detached/exported copy).
    ExportedCopy,
    /// Container `db_uuid` differs from the `db_uuid` recorded when the subscription started.
    ContainerUuidMismatch,
    /// Disabled automatically after an apply error (`disable_on_error = true`).
    ApplyError,
}

impl DisableReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DisableReason::ForkedBranch => "forked branch",
            DisableReason::ExportedCopy => "exported/copied container",
            DisableReason::ContainerUuidMismatch => "copied container (db_uuid mismatch)",
            DisableReason::ApplyError => "apply error",
        }
    }
}

/// Origin facts checked before starting or stepping a subscription apply worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BranchOriginInfo {
    pub has_parent: bool,
    pub is_exported_copy: bool,
    pub expected_db_uuid: Option<[u8; 16]>,
    pub current_db_uuid: [u8; 16],
}

impl BranchOriginInfo {
    pub fn from_status(status: BranchOriginStatus, expected_db_uuid: Option<[u8; 16]>) -> Self {
        Self {
            has_parent: status.has_parent,
            is_exported_copy: status.is_exported_copy,
            expected_db_uuid,
            current_db_uuid: status.db_uuid,
        }
    }

    /// Return the disable reason if this branch is a copy or fork where apply workers must not run.
    pub fn should_disable_apply(&self) -> Option<DisableReason> {
        if self.is_exported_copy {
            return Some(DisableReason::ExportedCopy);
        }
        if self.has_parent {
            return Some(DisableReason::ForkedBranch);
        }
        if let Some(expected) = self.expected_db_uuid
            && expected != self.current_db_uuid {
                return Some(DisableReason::ContainerUuidMismatch);
            }
        None
    }
}

/// Verify that a subscription apply worker is allowed to run on `branch`.
pub fn check_branch_eligible(branch: &BranchOriginInfo) -> Result<()> {
    if let Some(reason) = branch.should_disable_apply() {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("logical replication apply worker is disabled on {}", reason.as_str()),
        )
        .with_hint("Apply workers never run on copied or forked branches."));
    }
    Ok(())
}

/// Column description inside an incoming logical relation schema message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingColumn {
    pub name: String,
    pub type_oid: Oid,
    pub type_mod: i32,
    pub is_key: bool,
}

/// Relation schema cached by the subscriber apply worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingRelation {
    pub remote_rel_id: u32,
    pub namespace: String,
    pub name: String,
    pub replica_identity: ReplicaIdentity,
    pub columns: Vec<IncomingColumn>,
}

impl IncomingRelation {
    pub fn resolved_namespace(&self) -> &str {
        if self.namespace.is_empty() {
            "pg_catalog"
        } else {
            &self.namespace
        }
    }
}

/// Column value decoded from `pgoutput` `TupleData` or a `LogicalCommitRecord`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IncomingValue {
    Null,
    UnchangedToast,
    Text(String),
    Binary(Vec<u8>),
}

/// Wire-independent decoded logical replication message consumed by [`SubscriptionApplyWorker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IncomingMessage {
    Begin {
        final_lsn: u64,
        commit_time_us: i64,
        xid: u32,
    },
    Commit {
        commit_lsn: u64,
        end_lsn: u64,
        commit_time_us: i64,
    },
    Origin {
        origin_lsn: u64,
        origin_name: String,
    },
    Relation(IncomingRelation),
    Insert {
        remote_rel_id: u32,
        new_tuple: Vec<IncomingValue>,
    },
    Update {
        remote_rel_id: u32,
        old_key: Option<Vec<IncomingValue>>,
        old_tuple: Option<Vec<IncomingValue>>,
        new_tuple: Vec<IncomingValue>,
    },
    Delete {
        remote_rel_id: u32,
        old_key: Option<Vec<IncomingValue>>,
        old_tuple: Option<Vec<IncomingValue>>,
    },
    Truncate {
        remote_rel_ids: Vec<u32>,
        cascade: bool,
        restart_identity: bool,
    },
}

fn convert_value(v: &LogicalColumnValue) -> IncomingValue {
    match v {
        LogicalColumnValue::Null => IncomingValue::Null,
        LogicalColumnValue::UnchangedToast => IncomingValue::UnchangedToast,
        LogicalColumnValue::Text(s) => IncomingValue::Text(s.clone()),
        LogicalColumnValue::Binary(b) => IncomingValue::Binary(b.clone()),
    }
}

fn convert_replident(r: LogicalReplicaIdentity) -> ReplicaIdentity {
    match r {
        LogicalReplicaIdentity::Default => ReplicaIdentity::Default,
        LogicalReplicaIdentity::Nothing => ReplicaIdentity::Nothing,
        LogicalReplicaIdentity::Full => ReplicaIdentity::Full,
        LogicalReplicaIdentity::Index => ReplicaIdentity::Index,
    }
}

/// Convert a core [`LogicalCommitRecord`] into the exact ordered `pgoutput` message sequence.
pub fn messages_from_commit(rec: &LogicalCommitRecord) -> Vec<IncomingMessage> {
    let mut out = Vec::with_capacity(rec.changes.len().saturating_add(3));
    out.push(IncomingMessage::Begin {
        final_lsn: rec.end_lsn,
        commit_time_us: rec.commit_time_us,
        xid: rec.xid as u32,
    });
    if let Some(origin) = &rec.origin {
        out.push(IncomingMessage::Origin {
            origin_lsn: origin.origin_lsn,
            origin_name: origin.origin_name.clone(),
        });
    }
    for ev in &rec.changes {
        match &ev.kind {
            LogicalChangeKind::Relation(rel) => {
                out.push(IncomingMessage::Relation(IncomingRelation {
                    remote_rel_id: rel.rel_id,
                    namespace: rel.namespace.clone(),
                    name: rel.name.clone(),
                    replica_identity: convert_replident(rel.replica_identity),
                    columns: rel
                        .columns
                        .iter()
                        .filter(|c| !c.dropped)
                        .map(|c| IncomingColumn {
                            name: c.name.clone(),
                            type_oid: c.type_oid,
                            type_mod: c.type_mod,
                            is_key: c.is_key,
                        })
                        .collect(),
                }));
            }
            LogicalChangeKind::Insert { rel_id, new_tuple } => {
                out.push(IncomingMessage::Insert {
                    remote_rel_id: *rel_id,
                    new_tuple: new_tuple.values.iter().map(convert_value).collect(),
                });
            }
            LogicalChangeKind::Update { rel_id, old_key, old_tuple, new_tuple } => {
                out.push(IncomingMessage::Update {
                    remote_rel_id: *rel_id,
                    old_key: old_key.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                    old_tuple: old_tuple.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                    new_tuple: new_tuple.values.iter().map(convert_value).collect(),
                });
            }
            LogicalChangeKind::Delete { rel_id, old_key, old_tuple } => {
                out.push(IncomingMessage::Delete {
                    remote_rel_id: *rel_id,
                    old_key: old_key.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                    old_tuple: old_tuple.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                });
            }
            LogicalChangeKind::Truncate { rel_ids, cascade, restart_identity } => {
                out.push(IncomingMessage::Truncate {
                    remote_rel_ids: rel_ids.clone(),
                    cascade: *cascade,
                    restart_identity: *restart_identity,
                });
            }
            LogicalChangeKind::Origin(origin) => {
                out.push(IncomingMessage::Origin {
                    origin_lsn: origin.origin_lsn,
                    origin_name: origin.origin_name.clone(),
                });
            }
            LogicalChangeKind::Message { .. } => {}
        }
    }
    out.push(IncomingMessage::Commit {
        commit_lsn: rec.lsn,
        end_lsn: rec.end_lsn,
        commit_time_us: rec.commit_time_us,
    });
    out
}

/// Cumulative apply worker counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplyStats {
    pub txns_applied: u64,
    pub txns_skipped_origin: u64,
    pub txns_skipped_lsn: u64,
    pub inserts: u64,
    pub updates: u64,
    pub deletes: u64,
    pub truncates: u64,
    pub errors: u64,
}

/// Outcome of attempting to apply one remote transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyTxnOutcome {
    Applied { end_lsn: u64 },
    SkippedOrigin,
    SkippedLsn,
    Disabled(DisableReason),
}

/// Subscriber-side logical replication apply worker.
#[derive(Clone, Debug)]
pub struct SubscriptionApplyWorker {
    pub sub_oid: Oid,
    pub sub_name: String,
    /// Replication origin name stamped onto commits applied by this worker (`pg_<sub_oid>`).
    pub origin_name: String,
    /// Optional local cluster origin name to reject echoed changes even when `origin_filter = Any`.
    pub local_origin_name: Option<String>,
    pub origin_filter: OriginFilter,
    pub skip_lsn: u64,
    pub enabled: bool,
    pub disable_on_error: bool,
    pub disabled_reason: Option<DisableReason>,
    pub last_applied_lsn: u64,
    pub stats: ApplyStats,
    relations: HashMap<u32, IncomingRelation>,
}

impl SubscriptionApplyWorker {
    pub fn new(sub_oid: Oid, sub_name: impl Into<String>, origin_filter: OriginFilter) -> Self {
        Self {
            sub_oid,
            sub_name: sub_name.into(),
            origin_name: format!("pg_{sub_oid}"),
            local_origin_name: None,
            origin_filter,
            skip_lsn: 0,
            enabled: true,
            disable_on_error: false,
            disabled_reason: None,
            last_applied_lsn: 0,
            stats: ApplyStats::default(),
            relations: HashMap::new(),
        }
    }

    /// Automatically disable this worker if running on a forked branch or copied container.
    pub fn check_and_disable_if_copied(&mut self, branch: &BranchOriginInfo) -> Option<DisableReason> {
        if let Some(reason) = branch.should_disable_apply() {
            self.enabled = false;
            self.disabled_reason = Some(reason);
            return Some(reason);
        }
        None
    }

    /// Look up a cached remote relation schema.
    pub fn cached_relation(&self, remote_rel_id: u32) -> Option<&IncomingRelation> {
        self.relations.get(&remote_rel_id)
    }

    /// Apply one complete remote transaction (`Begin` .. `Commit`) through `cx`.
    pub fn apply_transaction(
        &mut self,
        cx: &mut ExecContext,
        branch: &BranchOriginInfo,
        messages: &[IncomingMessage],
    ) -> Result<ApplyTxnOutcome> {
        if let Some(reason) = self.check_and_disable_if_copied(branch) {
            return Ok(ApplyTxnOutcome::Disabled(reason));
        }
        if !self.enabled {
            return Ok(ApplyTxnOutcome::Disabled(
                self.disabled_reason.unwrap_or(DisableReason::ApplyError),
            ));
        }

        // Inspect transaction metadata (Origin and Commit LSNs) before mutating any local row.
        let mut origin_name: Option<&str> = None;
        let mut commit_lsn = 0u64;
        let mut end_lsn = 0u64;
        for msg in messages {
            match msg {
                IncomingMessage::Origin { origin_name: name, .. } => {
                    origin_name = Some(name.as_str());
                }
                IncomingMessage::Commit { commit_lsn: c, end_lsn: e, .. } => {
                    commit_lsn = *c;
                    end_lsn = *e;
                }
                _ => {}
            }
        }

        if end_lsn > 0 && end_lsn <= self.last_applied_lsn {
            self.stats.txns_skipped_lsn = self.stats.txns_skipped_lsn.saturating_add(1);
            return Ok(ApplyTxnOutcome::SkippedLsn);
        }
        if self.skip_lsn > 0 && commit_lsn > 0 && commit_lsn <= self.skip_lsn {
            if end_lsn > self.last_applied_lsn {
                self.last_applied_lsn = end_lsn;
            }
            self.stats.txns_skipped_lsn = self.stats.txns_skipped_lsn.saturating_add(1);
            return Ok(ApplyTxnOutcome::SkippedLsn);
        }

        // Loop-free origin filtering.
        if let Some(orig) = origin_name {
            let is_self = orig == self.origin_name
                || self.local_origin_name.as_deref() == Some(orig);
            if is_self || self.origin_filter == OriginFilter::None {
                if end_lsn > self.last_applied_lsn {
                    self.last_applied_lsn = end_lsn;
                }
                self.stats.txns_skipped_origin = self.stats.txns_skipped_origin.saturating_add(1);
                return Ok(ApplyTxnOutcome::SkippedOrigin);
            }
        }

        // Stamp replication origin session state when a server origin store is attached.
        let origin_svc = cx.se.services.replication_origins();
        let prev_origin = origin_svc.and_then(|o| o.session());
        let local_origin_oid = cx
            .se
            .env
            .snapshot()
            .data()
            .replication_origins
            .values()
            .find(|o| o.name == self.origin_name)
            .map(|o| o.oid);
        if let (Some(svc), Some(oid)) = (origin_svc, local_origin_oid) {
            if prev_origin.is_none() {
                svc.set_session(Some(oid));
            }
            if end_lsn > 0 {
                svc.set_commit_position(Some(end_lsn));
            }
        }

        let res = self.apply_messages_inner(cx, messages);

        if let (Some(svc), Some(oid)) = (origin_svc, local_origin_oid) {
            if res.is_ok() && end_lsn > 0 {
                let local_lsn = cx.txn.commit_position().unwrap_or(0);
                let _ = svc.set_progress(oid, Some((end_lsn, local_lsn)));
            }
            svc.set_commit_position(None);
            if prev_origin.is_none() {
                svc.set_session(None);
            }
        }

        match res {
            Ok(()) => {
                if end_lsn > self.last_applied_lsn {
                    self.last_applied_lsn = end_lsn;
                }
                self.stats.txns_applied = self.stats.txns_applied.saturating_add(1);
                Ok(ApplyTxnOutcome::Applied { end_lsn })
            }
            Err(e) => {
                self.stats.errors = self.stats.errors.saturating_add(1);
                if self.disable_on_error {
                    self.enabled = false;
                    self.disabled_reason = Some(DisableReason::ApplyError);
                }
                Err(e)
            }
        }
    }

    fn apply_messages_inner(&mut self, cx: &mut ExecContext, messages: &[IncomingMessage]) -> Result<()> {
        for msg in messages {
            match msg {
                IncomingMessage::Begin { .. }
                | IncomingMessage::Commit { .. }
                | IncomingMessage::Origin { .. } => {}
                IncomingMessage::Relation(rel) => {
                    self.relations.insert(rel.remote_rel_id, rel.clone());
                }
                IncomingMessage::Insert { remote_rel_id, new_tuple } => {
                    let remote = self.require_relation(*remote_rel_id)?.clone();
                    let td = resolve_local_table(cx, &remote)?;
                    let row = decode_full_row(cx, &td, &remote, new_tuple, None)?;
                    let mut rt = Runtime::default();
                    let mut ex = Executor::new(&mut rt, cx);
                    let rowid = rowstore::insert_heap(&mut ex, &td, &row)?;
                    index_maint::insert_entries(&mut ex, &td, rowid, &row)?;
                    self.stats.inserts = self.stats.inserts.saturating_add(1);
                }
                IncomingMessage::Update { remote_rel_id, old_key, old_tuple, new_tuple } => {
                    let remote = self.require_relation(*remote_rel_id)?.clone();
                    let td = resolve_local_table(cx, &remote)?;
                    let (search_vals, key_only) = match (old_key, old_tuple) {
                        (Some(k), _) => (k.as_slice(), true),
                        (None, Some(o)) => (o.as_slice(), false),
                        // If publisher sent only new_tuple (PK unchanged), match key columns from new_tuple.
                        (None, None) => (new_tuple.as_slice(), true),
                    };
                    let search = decode_match_pairs(cx, &td, &remote, search_vals, key_only)?;
                    if let Some((rowid, old_row)) = find_matching_row(cx, &td, &search)? {
                        let new_row = decode_full_row(cx, &td, &remote, new_tuple, Some(&old_row))?;
                        let mut rt = Runtime::default();
                        let mut ex = Executor::new(&mut rt, cx);
                        rowstore::write_row(&mut ex, &td, rowid, &new_row)?;
                        index_maint::update_entries(&mut ex, &td, rowid, &old_row, &new_row, None)?;
                        self.stats.updates = self.stats.updates.saturating_add(1);
                    }
                }
                IncomingMessage::Delete { remote_rel_id, old_key, old_tuple } => {
                    let remote = self.require_relation(*remote_rel_id)?.clone();
                    let td = resolve_local_table(cx, &remote)?;
                    let (search_vals, key_only) = match (old_key, old_tuple) {
                        (Some(k), _) => (k.as_slice(), true),
                        (None, Some(o)) => (o.as_slice(), false),
                        (None, None) => {
                            return Err(PgError::new(
                                SqlState::PROTOCOL_VIOLATION,
                                "logical replication DELETE message is missing old tuple or key",
                            ));
                        }
                    };
                    let search = decode_match_pairs(cx, &td, &remote, search_vals, key_only)?;
                    if let Some((rowid, old_row)) = find_matching_row(cx, &td, &search)? {
                        let mut rt = Runtime::default();
                        let mut ex = Executor::new(&mut rt, cx);
                        index_maint::delete_entries(&mut ex, &td, rowid, &old_row)?;
                        rowstore::delete_heap(&mut ex, td.oid, rowid)?;
                        self.stats.deletes = self.stats.deletes.saturating_add(1);
                    }
                }
                IncomingMessage::Truncate { remote_rel_ids, .. } => {
                    for remote_rel_id in remote_rel_ids {
                        let remote = self.require_relation(*remote_rel_id)?.clone();
                        let td = resolve_local_table(cx, &remote)?;
                        let mut rt = Runtime::default();
                        let mut ex = Executor::new(&mut rt, cx);
                        rowstore::delete_relation_data(&mut ex, td.oid)?;
                        for idx in &td.indexes {
                            rowstore::delete_relation_data(&mut ex, idx.oid)?;
                        }
                    }
                    self.stats.truncates = self.stats.truncates.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    fn require_relation(&self, remote_rel_id: u32) -> Result<&IncomingRelation> {
        self.relations.get(&remote_rel_id).ok_or_else(|| {
            PgError::new(
                SqlState::PROTOCOL_VIOLATION,
                format!("logical replication received row change for unknown remote relation {remote_rel_id}"),
            )
        })
    }
}

fn resolve_local_table(cx: &ExecContext, remote: &IncomingRelation) -> Result<Rc<TableDesc>> {
    let ns_name = remote.resolved_namespace();
    let rel_oid = {
        let snap = cx.se.env.snapshot();
        let ns = snap.namespace_by_name(ns_name).ok_or_else(|| {
            PgError::new(
                SqlState::UNDEFINED_TABLE,
                format!("logical replication target relation \"{ns_name}.{}\" does not exist", remote.name),
            )
        })?;
        snap.user_relations()
            .find(|r| r.namespace == ns.oid && r.name == remote.name)
            .map(|r| r.oid)
            .ok_or_else(|| {
                PgError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("logical replication target relation \"{ns_name}.{}\" does not exist", remote.name),
                )
            })?
    };
    tabledesc::table_desc(cx, rel_oid)
}

fn decode_datum(cx: &ExecContext, col_ty: pgarbor_types::TypeId, val: &IncomingValue) -> Result<Datum> {
    let io_ctx = cx.se.io_ctx();
    match val {
        IncomingValue::Null => Ok(Datum::Null),
        IncomingValue::UnchangedToast => Err(PgError::internal(
            "unchanged TOAST column cannot be decoded without existing row",
        )),
        IncomingValue::Text(s) => io::input(&io_ctx, col_ty, s),
        IncomingValue::Binary(b) => io::recv(&io_ctx, col_ty, b),
    }
}

fn decode_full_row(
    cx: &ExecContext,
    td: &TableDesc,
    remote: &IncomingRelation,
    values: &[IncomingValue],
    existing: Option<&[Datum]>,
) -> Result<Vec<Datum>> {
    if values.len() != remote.columns.len() {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!(
                "logical replication tuple column count {} does not match relation \"{}\" ({})",
                values.len(),
                remote.name,
                remote.columns.len()
            ),
        ));
    }
    let mut row: Vec<Datum> = td
        .cols
        .iter()
        .enumerate()
        .map(|(slot, col)| {
            if let Some(old) = existing.and_then(|r| r.get(slot)) {
                old.clone()
            } else {
                col.missing.clone().unwrap_or(Datum::Null)
            }
        })
        .collect();

    for (rcol, rval) in remote.columns.iter().zip(values.iter()) {
        let Some((slot, lcol)) = td
            .cols
            .iter()
            .enumerate()
            .find(|(_, c)| !c.dropped && c.name == rcol.name)
        else {
            continue;
        };
        if matches!(rval, IncomingValue::UnchangedToast) {
            if let Some(old) = existing.and_then(|r| r.get(slot)) {
                row[slot] = old.clone();
            }
            continue;
        }
        row[slot] = decode_datum(cx, lcol.ty, rval)?;
    }
    Ok(row)
}

fn decode_match_pairs(
    cx: &ExecContext,
    td: &TableDesc,
    remote: &IncomingRelation,
    values: &[IncomingValue],
    key_only: bool,
) -> Result<Vec<(usize, Datum)>> {
    let mut pairs = Vec::new();
    let cols_iter: Vec<&IncomingColumn> = if key_only && values.len() != remote.columns.len() {
        remote.columns.iter().filter(|c| c.is_key).collect()
    } else {
        remote.columns.iter().collect()
    };
    if cols_iter.len() != values.len() {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!(
                "logical replication key/old tuple length {} does not match expected {} columns for \"{}\"",
                values.len(),
                cols_iter.len(),
                remote.name
            ),
        ));
    }
    for (rcol, rval) in cols_iter.into_iter().zip(values.iter()) {
        if key_only && !rcol.is_key {
            continue;
        }
        if matches!(rval, IncomingValue::UnchangedToast) {
            continue;
        }
        let Some((slot, lcol)) = td
            .cols
            .iter()
            .enumerate()
            .find(|(_, c)| !c.dropped && c.name == rcol.name)
        else {
            continue;
        };
        pairs.push((slot, decode_datum(cx, lcol.ty, rval)?));
    }
    Ok(pairs)
}

fn find_matching_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    match_pairs: &[(usize, Datum)],
) -> Result<Option<(u64, Vec<Datum>)>> {
    if match_pairs.is_empty() {
        return Ok(None);
    }
    let mut cur = HeapCursor::by_rowid(td.oid);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    while let Some((rowid, row)) = cur.next(&mut ex, td, None)? {
        let mut all_match = true;
        for &(slot, ref expected) in match_pairs {
            let actual = row.get(slot).unwrap_or(&Datum::Null);
            let col_ty = td.cols[slot].ty;
            if !not_distinct(&ex.se().env, col_ty, actual, expected)? {
                all_match = false;
                break;
            }
        }
        if all_match {
            return Ok(Some((rowid, row)));
        }
    }
    Ok(None)
}
