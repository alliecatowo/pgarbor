//! PG v3 logical replication walsender (`replication=database` + `pgoutput`).
//!
//! Handles:
//! - `IDENTIFY_SYSTEM` (`systemid`, `timeline`, `xlogpos`, `dbname`)
//! - `SHOW <name>`
//! - `CREATE_REPLICATION_SLOT <name> [TEMPORARY] LOGICAL <plugin> [...]`
//! - `DROP_REPLICATION_SLOT <name> [WAIT]`
//! - `START_REPLICATION SLOT <name> LOGICAL <start_lsn> [(proto_version '1'|'2', publication_names '...')]`
//!
//! Streams `CopyBothResponse` (`W`), `XLogData` (`w`) carrying `pgoutput` binary messages
//! (`Begin`, `Relation`, `Insert`, `Update`, `Delete`, `Truncate`, `Commit`), handles client
//! `StandbyStatusUpdate` (`r`) and `HotStandbyFeedback` (`h`), sends `PrimaryKeepalive` (`k`),
//! and terminates cleanly on `CopyDone` (`c`) or disconnect.
//!
//! See `contracts/amendments/wire-logical-repl-01.md`.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use pgarbor::{BranchRef, Database, Session};
use pgarbor_catalog::env::CatalogEnv;
use pgarbor_catalog::model::relation::{RelKind, ReplicaIdentity};
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use pgarbor_common::{BranchId, KvRead, Oid, PgError, RelId, Result, RowHeader, Severity, SqlState};
use pgarbor_core::alloc::row_key;
use pgarbor_core::logical_changes::{
    commit_lsn_for_seq, unix_ms_to_pg_us, LogicalChangeKind, LogicalChangeLog, LogicalChangeRecorder,
    LogicalColumn, LogicalColumnValue, LogicalCommitRecord, LogicalRelation, LogicalReplicaIdentity,
    LogicalTuple, OriginFilter, WalLevel,
};
use pgarbor_core::logical_slots::{
    CreateSlotOptions, LogicalSlot, LogicalSlotManager, StartReplicationOptions,
};
use pgarbor_core::{BranchHead, SessionRequest, SessionId};
use pgarbor_types::context::{IoConfig, IoCtx};
use pgarbor_types::io as type_io;
use pgarbor_types::tuple as row_tuple;
use pgarbor_types::Datum;

use crate::backend::{Backend, CopyResponse, RowField};
use crate::conn_io::ConnIo;
use crate::error::{WireError, WireResult};
use crate::framing::Polled;
use crate::frontend::Frontend;
use crate::pgoutput::{
    PgOutputColumn, PgOutputEncoder, PgOutputMessage, PgOutputOptions, PgOutputRelation,
    PgOutputTupleValue, TRUNCATE_CASCADE, TRUNCATE_RESTART_IDENTITY,
};
use crate::repl_proto::{
    decode_copy_both_message, encode_copy_both_message, format_lsn, parse_repl_command,
    CopyBothMessage, ReplCommand, SnapshotAction,
};
use crate::result_encode;
use crate::session_loop::SharedIo;
use crate::shared::Shared;

/// PG `postgres` database OID.
const POSTGRES_DB_OID: Oid = 5;
/// PG `TEXTOID` used for text-valued replication command result columns.
const TEXT_OID: u32 = 25;
/// PG `INT4OID` used for `timeline` in `IDENTIFY_SYSTEM`.
const INT4_OID: u32 = 23;
/// Keepalive idle interval during `START_REPLICATION`.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// Wait interval between checking for new committed logical changes.
const STREAM_POLL_INTERVAL: Duration = Duration::from_millis(25);

fn now_pg_us() -> i64 {
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    unix_ms_to_pg_us(unix_ms)
}

/// Shared logical replication state owned by [`crate::shared::Shared`].
pub struct LogicalReplHub {
    pub change_log: LogicalChangeLog,
    pub slots: LogicalSlotManager,
    active_slot_count: AtomicUsize,
    capture_state: Mutex<HashMap<(BranchId, Oid), BranchHead>>,
    wake_mu: Mutex<u64>,
    wake_cv: Condvar,
}

impl LogicalReplHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            change_log: LogicalChangeLog::new(),
            slots: LogicalSlotManager::new(),
            active_slot_count: AtomicUsize::new(0),
            capture_state: Mutex::new(HashMap::new()),
            wake_mu: Mutex::new(0),
            wake_cv: Condvar::new(),
        })
    }

    /// Fast-path check avoiding any snapshot/diff work when no logical slots exist.
    pub fn has_slots(&self) -> bool {
        self.active_slot_count.load(Ordering::Acquire) > 0
    }

    /// Wake all waiting walsender streams (after a commit or shutdown request).
    pub fn notify_all(&self) {
        let mut seq = self.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.wake_cv.notify_all();
    }

    /// Wait up to `timeout` for a commit or shutdown wakeup.
    fn wait_for_event(&self, seen_seq: u64, timeout: Duration) -> u64 {
        let guard = self.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != seen_seq {
            return *guard;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (guard, _) = self.wake_cv.wait_timeout(guard, timeout).unwrap_or_else(|e| e.into_inner());
            *guard
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = timeout;
            *guard
        }
    }

    fn current_wake_seq(&self) -> u64 {
        *self.wake_mu.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Seed the baseline `BranchHead` when a logical slot is created on `(branch, db_oid)`.
    fn seed_baseline(&self, db: &Database, branch: BranchId, db_oid: Oid) -> Result<()> {
        let head = db.engine().branch_head(&branch, db_oid)?;
        let mut state = self.capture_state.lock().unwrap_or_else(|e| e.into_inner());
        state.entry((branch, db_oid)).or_insert(head);
        Ok(())
    }
}

/// Capture the container `commit_seq` before a SQL statement executes.
pub(crate) fn capture_before_head(shared: &Shared, _session: &Session) -> u64 {
    if shared.config.on_commit.is_none() && !shared.logical_repl.has_slots() {
        return 0;
    }
    shared.db.engine().container().commit_seq().0
}

/// Notify replication hooks after a SQL statement or `Sync` finishes.
///
/// Always invokes `ServerConfig::on_commit` when `commit_seq` advanced.
/// When at least one logical slot exists, records committed row changes into `LogicalChangeLog`
/// and wakes streaming walsenders.
pub(crate) fn after_sql_statement(shared: &Shared, session: &Session, before_seq: u64, sql_hint: &str) {
    let has_on_commit = shared.config.on_commit.is_some();
    let has_slots = shared.logical_repl.has_slots();
    if !has_on_commit && !has_slots {
        return;
    }
    let after_seq = shared.db.engine().container().commit_seq().0;
    if after_seq <= before_seq {
        return;
    }
    if let Some(cb) = &shared.config.on_commit {
        cb(after_seq);
    }
    if !has_slots {
        return;
    }
    let Some(branch_id) = resolve_branch_id(&shared.db, &shared.config.branch_ref()) else {
        return;
    };
    let db_oid = resolve_database_oid(&shared.db, branch_id, session.database_name());
    let _ = capture_committed_changes(&shared.db, &shared.logical_repl, branch_id, db_oid, sql_hint);
}

fn resolve_branch_id(db: &Database, branch_ref: &BranchRef) -> Option<BranchId> {
    match branch_ref {
        BranchRef::Id(id) => Some(*id),
        BranchRef::Name(_) => db.engine().branches().get(branch_ref).ok().map(|r| r.id),
    }
}

fn resolve_database_oid(db: &Database, branch_id: BranchId, db_name: &str) -> Oid {
    if db_name == "postgres" {
        return POSTGRES_DB_OID;
    }
    db.engine()
        .branch_head(&branch_id, POSTGRES_DB_OID)
        .ok()
        .and_then(|head| CatalogSnapshot::load(&head).ok())
        .and_then(|snap| snap.database_by_name(db_name).map(|d| d.oid))
        .unwrap_or(POSTGRES_DB_OID)
}

/// Diff the last captured `BranchHead` against the current committed `BranchHead` and append a
/// `LogicalCommitRecord` to `hub.change_log` if any user table rows changed.
fn capture_committed_changes(
    db: &Database,
    hub: &LogicalReplHub,
    branch_id: BranchId,
    db_oid: Oid,
    sql_hint: &str,
) -> Result<()> {
    let key = (branch_id, db_oid);
    let mut state = hub.capture_state.lock().unwrap_or_else(|e| e.into_inner());
    let after_head = db.engine().branch_head(&branch_id, db_oid)?;
    let after_seq = after_head.snapshot.commit_seq();
    let Some(before_head) = state.get(&key).cloned() else {
        state.insert(key, after_head);
        return Ok(());
    };
    if after_seq <= before_head.snapshot.commit_seq() {
        return Ok(());
    }

    let before_snap = CatalogSnapshot::load(&before_head)?;
    let after_snap = CatalogSnapshot::load(&after_head)?;
    let after_env = CatalogEnv::new(after_snap.clone(), &SearchPath::default(), 10)?;
    let before_env = CatalogEnv::new(before_snap.clone(), &SearchPath::default(), 10)?;
    let io_cfg = IoConfig::default();
    let after_io = IoCtx::new(&after_env, &io_cfg);
    let before_io = IoCtx::new(&before_env, &io_cfg);

    let mut recorder = LogicalChangeRecorder::new(WalLevel::Logical, branch_id, db_oid, after_seq.0);
    let is_truncate = sql_hint.to_ascii_uppercase().contains("TRUNCATE");

    let mut rel_ids: BTreeSet<RelId> = BTreeSet::new();
    for rel in after_snap.user_relations() {
        if rel.kind == RelKind::Table && rel.oid >= 16384 {
            rel_ids.insert(rel.oid);
        }
    }

    for rel_oid in rel_ids {
        let Some(after_rel) = after_snap.relation(rel_oid) else { continue };
        let logical_rel = build_logical_relation(&after_snap, rel_oid);
        let Some(logical_rel) = logical_rel else { continue };
        let before_rel = before_snap.relation(rel_oid);

        let before_rows = scan_table_rows(&before_head, rel_oid)?;
        let after_rows = scan_table_rows(&after_head, rel_oid)?;
        if before_rows == after_rows {
            continue;
        }

        recorder.record_relation(logical_rel.clone());

        if is_truncate && !before_rows.is_empty() && after_rows.is_empty() {
            let upper = sql_hint.to_ascii_uppercase();
            recorder.record_truncate(
                vec![logical_rel.clone()],
                vec![rel_oid],
                upper.contains("CASCADE"),
                upper.contains("RESTART IDENTITY"),
            );
            continue;
        }

        let key_indices = replica_key_indices(&after_snap, after_rel);
        let mut emitted_delete_keys = Vec::new();

        for (rowid, new_bytes) in &after_rows {
            match before_rows.get(rowid) {
                None => {
                    let tuple = decode_logical_tuple(&after_io, after_rel, new_bytes)?;
                    recorder.record_insert(None, rel_oid, tuple);
                }
                Some(old_bytes) if old_bytes != new_bytes => {
                    let new_tuple = decode_logical_tuple(&after_io, after_rel, new_bytes)?;
                    let (old_key, old_tuple) = match (before_rel, after_rel.replica_identity) {
                        (Some(brel), ReplicaIdentity::Full) => {
                            let old = decode_logical_tuple(&before_io, brel, old_bytes)?;
                            (None, Some(old))
                        }
                        (Some(brel), _) if !key_indices.is_empty() => {
                            let old = decode_logical_tuple(&before_io, brel, old_bytes)?;
                            let kvals: Vec<LogicalColumnValue> = key_indices
                                .iter()
                                .filter_map(|&idx| old.values.get(idx).cloned())
                                .collect();
                            (Some(LogicalTuple::new(kvals)), None)
                        }
                        _ => (None, None),
                    };
                    recorder.record_update(None, rel_oid, old_key, old_tuple, new_tuple);
                }
                Some(_) => {}
            }
        }

        for (rowid, old_bytes) in &before_rows {
            if !after_rows.contains_key(rowid) {
                let (old_key, old_tuple) = match (before_rel, after_rel.replica_identity) {
                    (Some(brel), ReplicaIdentity::Full) => {
                        let old = decode_logical_tuple(&before_io, brel, old_bytes)?;
                        (None, Some(old))
                    }
                    (Some(brel), _) => {
                        let old = decode_logical_tuple(&before_io, brel, old_bytes)?;
                        let kvals: Vec<LogicalColumnValue> = if key_indices.is_empty() {
                            old.values
                        } else {
                            key_indices
                                .iter()
                                .filter_map(|&idx| old.values.get(idx).cloned())
                                .collect()
                        };
                        (Some(LogicalTuple::new(kvals)), None)
                    }
                    (None, _) => (None, None),
                };
                emitted_delete_keys.push((old_key, old_tuple));
            }
        }
        for (old_key, old_tuple) in emitted_delete_keys {
            recorder.record_delete(None, rel_oid, old_key, old_tuple);
        }
    }

    state.insert(key, after_head);
    drop(state);

    if let Some(record) = recorder.finish_commit(after_seq, now_pg_us()) {
        hub.change_log.append(record)?;
        hub.notify_all();
    }
    Ok(())
}

fn scan_table_rows(head: &BranchHead, rel_oid: RelId) -> Result<BTreeMap<u64, Vec<u8>>> {
    let lo = row_key(rel_oid, 0);
    let hi = row_key(rel_oid, u64::MAX);
    let mut rows = BTreeMap::new();
    for item in head.scan(Bound::Included(&lo[..]), Bound::Included(&hi[..]))? {
        let (k, v) = item?;
        if k.len() == 12 {
            let mut rb = [0u8; 8];
            rb.copy_from_slice(&k[4..12]);
            rows.insert(u64::from_be_bytes(rb), v);
        }
    }
    Ok(rows)
}

fn decode_logical_tuple(
    io_ctx: &IoCtx<'_>,
    rel: &pgarbor_catalog::model::relation::Relation,
    raw: &[u8],
) -> Result<LogicalTuple> {
    let (_header, tuple_bytes) = RowHeader::split(0, raw)?;
    let datums = row_tuple::decode_row(tuple_bytes)?;
    let mut values = Vec::with_capacity(rel.columns.len());
    for (idx, col) in rel.columns.iter().enumerate() {
        let datum = datums.get(idx).unwrap_or(&Datum::Null);
        if matches!(datum, Datum::Null) {
            values.push(LogicalColumnValue::Null);
        } else {
            let text = type_io::output(io_ctx, col.type_id, datum)?;
            values.push(LogicalColumnValue::Text(text));
        }
    }
    Ok(LogicalTuple::new(values))
}

fn replica_key_indices(
    snap: &CatalogSnapshot,
    rel: &pgarbor_catalog::model::relation::Relation,
) -> Vec<usize> {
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
    rel.columns
        .iter()
        .enumerate()
        .filter(|(_, c)| key_attnums.contains(&c.attnum))
        .map(|(i, _)| i)
        .collect()
}

fn build_logical_relation(snap: &CatalogSnapshot, rel_oid: RelId) -> Option<LogicalRelation> {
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

/// Publication filter for a `START_REPLICATION` stream.
#[derive(Clone, Debug, Default)]
struct PubFilter {
    names: Vec<String>,
}

impl PubFilter {
    fn allows(&self, snap: Option<&CatalogSnapshot>, rel_id: RelId, kind: PubOp) -> bool {
        if self.names.is_empty() {
            return true;
        }
        let Some(snap) = snap else { return false };
        let Some(rel) = snap.relation(rel_id) else { return false };
        let members = snap.publication_rels();
        let schemas = snap.publication_schemas();
        for p in snap.publications() {
            if !self.names.iter().any(|n| n == &p.name) {
                continue;
            }
            let op_ok = match kind {
                PubOp::Insert => p.insert,
                PubOp::Update => p.update,
                PubOp::Delete => p.delete,
                PubOp::Truncate => p.truncate,
            };
            if !op_ok {
                continue;
            }
            if p.all_tables
                || members.iter().any(|m| m.publication == p.oid && m.relid == rel_id)
                || schemas.iter().any(|s| s.publication == p.oid && s.schema == rel.namespace)
            {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Copy)]
enum PubOp {
    Insert,
    Update,
    Delete,
    Truncate,
}

fn to_pgoutput_relation(rel: &LogicalRelation) -> PgOutputRelation {
    PgOutputRelation {
        rel_id: rel.rel_id,
        namespace: rel.namespace.clone(),
        name: rel.name.clone(),
        replica_identity: rel.replica_identity.as_byte(),
        columns: rel
            .columns
            .iter()
            .filter(|c| !c.dropped)
            .map(|c| PgOutputColumn {
                flags: if c.is_key { 0x01 } else { 0x00 },
                name: c.name.clone(),
                type_oid: c.type_oid,
                type_mod: c.type_mod,
            })
            .collect(),
    }
}

fn to_pgoutput_tuple(t: &LogicalTuple) -> Vec<PgOutputTupleValue> {
    t.values
        .iter()
        .map(|v| match v {
            LogicalColumnValue::Null => PgOutputTupleValue::Null,
            LogicalColumnValue::UnchangedToast => PgOutputTupleValue::UnchangedToast,
            LogicalColumnValue::Text(s) => PgOutputTupleValue::Text(s.clone()),
            LogicalColumnValue::Binary(b) => PgOutputTupleValue::Binary(b.clone()),
        })
        .collect()
}

fn text_field(name: &str) -> RowField {
    RowField {
        name: name.to_owned(),
        table_oid: 0,
        column_attnum: 0,
        type_oid: TEXT_OID,
        type_len: -1,
        type_mod: -1,
        format: 0,
    }
}

fn int4_field(name: &str) -> RowField {
    RowField {
        name: name.to_owned(),
        table_oid: 0,
        column_attnum: 0,
        type_oid: INT4_OID,
        type_len: 4,
        type_mod: -1,
        format: 0,
    }
}

fn send_single_row(
    io: &mut ConnIo,
    fields: Vec<RowField>,
    row: Vec<Option<Vec<u8>>>,
    tag: &str,
) -> WireResult<()> {
    io.send(&Backend::RowDescription(fields))?;
    io.send(&Backend::DataRow(row))?;
    io.send_command_complete(tag)?;
    io.send_ready(pgarbor::TxnStatus::Idle)?;
    io.flush()
}

fn send_cmd_error(io: &mut ConnIo, err: &PgError) -> WireResult<()> {
    let mut reporter = crate::param_report::ParamReporter::new(&[]);
    result_encode::send_error_cycle(io, &mut reporter, &[], err, &[])?;
    io.send_ready(pgarbor::TxnStatus::Idle)?;
    io.flush()
}

fn format_db_system_id(db: &Database) -> String {
    let uuid = db.engine().container().db_uuid();
    let b = uuid.as_bytes();
    let id = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    id.to_string()
}

/// Drive a `replication=database` logical walsender connection until Terminate, EOF, or shutdown.
pub fn run_walsender(
    shared_io: SharedIo,
    shared: &Shared,
    session: &mut Session,
    branch_ref: &BranchRef,
) -> WireResult<()> {
    let session_id = SessionId(session.pid());
    let branch_id = resolve_branch_id(&shared.db, branch_ref)
        .ok_or_else(|| WireError::Pg(PgError::new(SqlState::UNDEFINED_OBJECT, "branch does not exist")))?;
    let db_oid = resolve_database_oid(&shared.db, branch_id, session.database_name());
    let result = run_walsender_loop(&shared_io, shared, session, branch_ref, branch_id, db_oid, session_id);
    shared.logical_repl.slots.drop_temp_slots_for_session(session_id);
    let remaining = shared.logical_repl.slots.list_slots(None).len();
    shared.logical_repl.active_slot_count.store(remaining, Ordering::Release);
    result
}

fn run_walsender_loop(
    shared_io: &SharedIo,
    shared: &Shared,
    session: &mut Session,
    branch_ref: &BranchRef,
    branch_id: BranchId,
    db_oid: Oid,
    session_id: SessionId,
) -> WireResult<()> {
    loop {
        if shared.is_stopping() {
            let err = PgError::new(SqlState::ADMIN_SHUTDOWN, "terminating connection due to administrator command")
                .with_severity(Severity::Fatal);
            return Err(WireError::Pg(err));
        }
        let polled = shared_io.borrow_mut().poll(Some(shared.config.idle_poll))?;
        let msg = match polled {
            Polled::Eof => return Ok(()),
            Polled::TimedOut => continue,
            Polled::Ready(m) => m,
        };
        match msg {
            Frontend::Terminate => return Ok(()),
            Frontend::Query(sql) => {
                let parsed = match parse_repl_command(&sql) {
                    Ok(Some(cmd)) => cmd,
                    Ok(None) => {
                        let mut io = shared_io.borrow_mut();
                        io.send(&Backend::EmptyQueryResponse)?;
                        io.send_ready(pgarbor::TxnStatus::Idle)?;
                        io.flush()?;
                        continue;
                    }
                    Err(err) => {
                        let mut io = shared_io.borrow_mut();
                        send_cmd_error(&mut io, &err)?;
                        continue;
                    }
                };
                match parsed {
                    ReplCommand::IdentifySystem => {
                        let seq = shared.db.engine().container().commit_seq();
                        let xlogpos = format_lsn(commit_lsn_for_seq(seq));
                        let sysid = format_db_system_id(&shared.db);
                        let dbname = Some(session.database_name().as_bytes().to_vec());
                        let mut io = shared_io.borrow_mut();
                        send_single_row(
                            &mut io,
                            vec![
                                text_field("systemid"),
                                int4_field("timeline"),
                                text_field("xlogpos"),
                                text_field("dbname"),
                            ],
                            vec![
                                Some(sysid.into_bytes()),
                                Some(b"1".to_vec()),
                                Some(xlogpos.into_bytes()),
                                dbname,
                            ],
                            "IDENTIFY_SYSTEM",
                        )?;
                    }
                    ReplCommand::Show(name) => match session.setting(&name) {
                        Ok(val) => {
                            let mut io = shared_io.borrow_mut();
                            send_single_row(
                                &mut io,
                                vec![text_field(&name)],
                                vec![Some(val.into_bytes())],
                                "SHOW",
                            )?;
                        }
                        Err(err) => {
                            let mut io = shared_io.borrow_mut();
                            send_cmd_error(&mut io, &err)?;
                        }
                    },
                    ReplCommand::CreateLogicalSlot { name, temporary, plugin, options } => {
                        match create_logical_slot(
                            shared,
                            session,
                            branch_ref,
                            branch_id,
                            db_oid,
                            name,
                            temporary,
                            plugin,
                            options.snapshot != SnapshotAction::Nothing,
                            options.two_phase,
                            options.failover,
                        ) {
                            Ok(slot_res) => {
                                let mut io = shared_io.borrow_mut();
                                send_single_row(
                                    &mut io,
                                    vec![
                                        text_field("slot_name"),
                                        text_field("consistent_point"),
                                        text_field("snapshot_name"),
                                        text_field("output_plugin"),
                                    ],
                                    vec![
                                        Some(slot_res.slot.name.into_bytes()),
                                        Some(format_lsn(slot_res.consistent_point_lsn).into_bytes()),
                                        slot_res.snapshot_name.map(String::into_bytes),
                                        Some(slot_res.slot.plugin.into_bytes()),
                                    ],
                                    "CREATE_REPLICATION_SLOT",
                                )?;
                            }
                            Err(err) => {
                                let mut io = shared_io.borrow_mut();
                                send_cmd_error(&mut io, &err)?;
                            }
                        }
                    }
                    ReplCommand::DropSlot { name, wait: _ } => {
                        match shared.logical_repl.slots.drop_slot(&name, Some(session_id)) {
                            Ok(_) => {
                                let remaining = shared.logical_repl.slots.list_slots(None).len();
                                shared.logical_repl.active_slot_count.store(remaining, Ordering::Release);
                                let mut io = shared_io.borrow_mut();
                                io.send_command_complete("DROP_REPLICATION_SLOT")?;
                                io.send_ready(pgarbor::TxnStatus::Idle)?;
                                io.flush()?;
                            }
                            Err(err) => {
                                let mut io = shared_io.borrow_mut();
                                send_cmd_error(&mut io, &err)?;
                            }
                        }
                    }
                    ReplCommand::StartLogicalReplication { slot_name, start_lsn, plugin_options } => {
                        stream_logical_slot(
                            shared_io,
                            shared,
                            branch_id,
                            db_oid,
                            session_id,
                            &slot_name,
                            start_lsn,
                            &plugin_options,
                        )?;
                    }
                }
            }
            Frontend::CopyData(_) | Frontend::CopyDone | Frontend::CopyFail(_) => {}
            _ => {
                let err = PgError::new(
                    SqlState::PROTOCOL_VIOLATION,
                    "unexpected message in replication mode",
                );
                let mut io = shared_io.borrow_mut();
                send_cmd_error(&mut io, &err)?;
            }
        }
    }
}

fn create_logical_slot(
    shared: &Shared,
    session: &Session,
    branch_ref: &BranchRef,
    branch_id: BranchId,
    db_oid: Oid,
    name: String,
    temporary: bool,
    plugin: String,
    export_snapshot: bool,
    two_phase: bool,
    failover: bool,
) -> Result<pgarbor_core::logical_slots::CreateSlotResult> {
    let wal_level = session
        .setting("wal_level")
        .ok()
        .and_then(|s| WalLevel::parse(&s).ok())
        .unwrap_or(WalLevel::Logical);
    let req = SessionRequest {
        branch: branch_ref.clone(),
        database_oid: db_oid,
        database_name: session.database_name().to_owned(),
        user: session.user_name().to_owned(),
        authenticated_role: session.current_user_oid(),
        application_name: "pgarbor-walsender".to_owned(),
        client_addr: None,
        client_port: None,
        server_addr: None,
        server_port: None,
        tls: None,
        cancel_key_len: 4,
        internal: true,
        autovacuum: false,
    };
    let handle = shared.db.engine().attach_session(&req)?;
    let opts = CreateSlotOptions {
        name,
        plugin,
        temporary,
        two_phase,
        failover,
        export_snapshot,
        wal_level: if wal_level == WalLevel::Minimal { WalLevel::Logical } else { wal_level },
        ..CreateSlotOptions::new("", "")
    };
    let created = shared.logical_repl.slots.create_slot(
        shared.db.engine(),
        &handle,
        &opts,
        &shared.logical_repl.change_log,
        Some(Duration::from_secs(5)),
    );
    drop(handle);
    if created.is_ok() {
        let _ = shared.logical_repl.seed_baseline(&shared.db, branch_id, db_oid);
        let count = shared.logical_repl.slots.list_slots(None).len();
        shared.logical_repl.active_slot_count.store(count, Ordering::Release);
    }
    created
}

fn stream_logical_slot(
    shared_io: &SharedIo,
    shared: &Shared,
    branch_id: BranchId,
    db_oid: Oid,
    session_id: SessionId,
    slot_name: &str,
    start_lsn: u64,
    plugin_options: &[(String, String)],
) -> WireResult<()> {
    let pg_opts = match PgOutputOptions::parse(plugin_options) {
        Ok(o) => o,
        Err(err) => {
            let mut io = shared_io.borrow_mut();
            return send_cmd_error(&mut io, &err);
        }
    };
    let origin_filter = match pg_opts.origin {
        crate::pgoutput::OriginMode::Any => OriginFilter::Any,
        crate::pgoutput::OriginMode::None => OriginFilter::None,
    };
    let start_opts = StartReplicationOptions {
        slot_name: slot_name.to_owned(),
        start_lsn,
        origin_filter,
        session_id,
        plugin_options: plugin_options.to_vec(),
    };
    let (slot, backlog) = match shared
        .logical_repl
        .slots
        .start_replication(&start_opts, &shared.logical_repl.change_log)
    {
        Ok(pair) => pair,
        Err(err) => {
            let mut io = shared_io.borrow_mut();
            return send_cmd_error(&mut io, &err);
        }
    };

    let result = stream_copy_both_loop(
        shared_io,
        shared,
        branch_id,
        db_oid,
        &slot,
        backlog,
        pg_opts,
        start_lsn,
        origin_filter,
    );
    let _ = shared.logical_repl.slots.stop_replication(slot_name, session_id);
    result
}

fn stream_copy_both_loop(
    shared_io: &SharedIo,
    shared: &Shared,
    branch_id: BranchId,
    db_oid: Oid,
    slot: &LogicalSlot,
    backlog: Vec<LogicalCommitRecord>,
    pg_opts: PgOutputOptions,
    start_lsn: u64,
    origin_filter: OriginFilter,
) -> WireResult<()> {
    {
        let mut io = shared_io.borrow_mut();
        io.send(&Backend::CopyBothResponse(CopyResponse {
            overall_format: 0,
            column_formats: Vec::new(),
        }))?;
        io.flush()?;
    }

    let pub_filter = PubFilter { names: pg_opts.publication_names.clone() };
    let mut encoder = PgOutputEncoder::new(pg_opts);
    let mut cursor_lsn = if start_lsn == 0 { slot.confirmed_flush_lsn } else { start_lsn };

    send_commits(
        shared_io,
        shared,
        branch_id,
        db_oid,
        &mut encoder,
        &pub_filter,
        backlog,
        &mut cursor_lsn,
    )?;

    let mut last_keepalive = pgarbor_common::time::Instant::now();
    while !shared.is_stopping() {
        let wake_seq = shared.logical_repl.current_wake_seq();
        let next_commits = shared.logical_repl.change_log.commits_since(
            branch_id,
            db_oid,
            cursor_lsn,
            origin_filter,
        );
        if !next_commits.is_empty() {
            send_commits(
                shared_io,
                shared,
                branch_id,
                db_oid,
                &mut encoder,
                &pub_filter,
                next_commits,
                &mut cursor_lsn,
            )?;
        }

        // Poll client for StandbyStatusUpdate ('r'), HotStandbyFeedback ('h'), CopyDone ('c'), Terminate ('X').
        let polled = shared_io.borrow_mut().poll(Some(STREAM_POLL_INTERVAL))?;
        match polled {
            Polled::Ready(Frontend::CopyData(data)) => {
                match decode_copy_both_message(&data) {
                    Ok(CopyBothMessage::StandbyStatusUpdate { flush_lsn, apply_lsn, reply_requested, .. }) => {
                        let confirmed = flush_lsn.max(apply_lsn);
                        if confirmed > 0 {
                            let _ = shared.logical_repl.slots.advance_confirmed_flush(
                                &slot.name,
                                confirmed,
                                Some(confirmed),
                            );
                        }
                        if reply_requested {
                            send_keepalive(shared_io, shared, cursor_lsn, false)?;
                            last_keepalive = pgarbor_common::time::Instant::now();
                        }
                    }
                    Ok(CopyBothMessage::HotStandbyFeedback { .. }) => {}
                    Ok(_) => {}
                    Err(err) => return Err(WireError::Pg(err)),
                }
            }
            Polled::Ready(Frontend::CopyDone) => {
                let mut io = shared_io.borrow_mut();
                io.send(&Backend::CopyDone)?;
                io.send_command_complete("COPY 0")?;
                io.send_ready(pgarbor::TxnStatus::Idle)?;
                io.flush()?;
                return Ok(());
            }
            Polled::Ready(Frontend::Terminate) | Polled::Eof => return Ok(()),
            Polled::Ready(_) => {}
            Polled::TimedOut => {
                if last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
                    send_keepalive(shared_io, shared, cursor_lsn, false)?;
                    last_keepalive = pgarbor_common::time::Instant::now();
                } else {
                    let _ = shared.logical_repl.wait_for_event(wake_seq, STREAM_POLL_INTERVAL);
                }
            }
        }
    }
    Ok(())
}

fn send_keepalive(
    shared_io: &SharedIo,
    shared: &Shared,
    cursor_lsn: u64,
    reply_requested: bool,
) -> WireResult<()> {
    let wal_end = commit_lsn_for_seq(shared.db.engine().container().commit_seq()).max(cursor_lsn);
    let body = encode_copy_both_message(&CopyBothMessage::PrimaryKeepalive {
        wal_end,
        server_time_us: now_pg_us(),
        reply_requested,
    });
    let mut io = shared_io.borrow_mut();
    io.send(&Backend::CopyData(body))?;
    io.flush()
}

fn send_commits(
    shared_io: &SharedIo,
    shared: &Shared,
    branch_id: BranchId,
    db_oid: Oid,
    encoder: &mut PgOutputEncoder,
    pub_filter: &PubFilter,
    commits: Vec<LogicalCommitRecord>,
    cursor_lsn: &mut u64,
) -> WireResult<()> {
    if commits.is_empty() {
        return Ok(());
    }
    let cat_snap = shared
        .db
        .engine()
        .branch_head(&branch_id, db_oid)
        .ok()
        .and_then(|head| CatalogSnapshot::load(&head).ok());

    let mut io = shared_io.borrow_mut();
    let mut sent_any = false;
    for rec in commits {
        let mut pending_rels: HashMap<RelId, PgOutputRelation> = HashMap::new();
        let mut frames: Vec<Vec<u8>> = Vec::new();
        let xid = u32::try_from(rec.xid).unwrap_or(u32::MAX);

        for ev in &rec.changes {
            match &ev.kind {
                LogicalChangeKind::Relation(rel) => {
                    pending_rels.insert(rel.rel_id, to_pgoutput_relation(rel));
                }
                LogicalChangeKind::Insert { rel_id, new_tuple } => {
                    if !pub_filter.allows(cat_snap.as_ref(), *rel_id, PubOp::Insert) {
                        continue;
                    }
                    if let Some(rel) = pending_rels.get(rel_id)
                        && let Some(rbytes) = encoder.encode_relation_if_changed(rel.clone())?
                    {
                        frames.push(rbytes);
                    }
                    let msg = PgOutputMessage::Insert {
                        stream_xid: None,
                        rel_id: *rel_id,
                        new_tuple: to_pgoutput_tuple(new_tuple),
                    };
                    frames.push(encoder.encode(&msg)?);
                }
                LogicalChangeKind::Update { rel_id, old_key, old_tuple, new_tuple } => {
                    if !pub_filter.allows(cat_snap.as_ref(), *rel_id, PubOp::Update) {
                        continue;
                    }
                    if let Some(rel) = pending_rels.get(rel_id)
                        && let Some(rbytes) = encoder.encode_relation_if_changed(rel.clone())?
                    {
                        frames.push(rbytes);
                    }
                    let msg = PgOutputMessage::Update {
                        stream_xid: None,
                        rel_id: *rel_id,
                        old_key: old_key.as_ref().map(to_pgoutput_tuple),
                        old_tuple: old_tuple.as_ref().map(to_pgoutput_tuple),
                        new_tuple: to_pgoutput_tuple(new_tuple),
                    };
                    frames.push(encoder.encode(&msg)?);
                }
                LogicalChangeKind::Delete { rel_id, old_key, old_tuple } => {
                    if !pub_filter.allows(cat_snap.as_ref(), *rel_id, PubOp::Delete) {
                        continue;
                    }
                    if let Some(rel) = pending_rels.get(rel_id)
                        && let Some(rbytes) = encoder.encode_relation_if_changed(rel.clone())?
                    {
                        frames.push(rbytes);
                    }
                    let msg = PgOutputMessage::Delete {
                        stream_xid: None,
                        rel_id: *rel_id,
                        old_key: old_key.as_ref().map(to_pgoutput_tuple),
                        old_tuple: old_tuple.as_ref().map(to_pgoutput_tuple),
                    };
                    frames.push(encoder.encode(&msg)?);
                }
                LogicalChangeKind::Truncate { rel_ids, cascade, restart_identity } => {
                    let allowed: Vec<Oid> = rel_ids
                        .iter()
                        .copied()
                        .filter(|&id| pub_filter.allows(cat_snap.as_ref(), id, PubOp::Truncate))
                        .collect();
                    if allowed.is_empty() {
                        continue;
                    }
                    for &id in &allowed {
                        if let Some(rel) = pending_rels.get(&id)
                            && let Some(rbytes) = encoder.encode_relation_if_changed(rel.clone())?
                        {
                            frames.push(rbytes);
                        }
                    }
                    let mut options = 0u8;
                    if *cascade {
                        options |= TRUNCATE_CASCADE;
                    }
                    if *restart_identity {
                        options |= TRUNCATE_RESTART_IDENTITY;
                    }
                    let msg = PgOutputMessage::Truncate {
                        stream_xid: None,
                        options,
                        rel_ids: allowed,
                    };
                    frames.push(encoder.encode(&msg)?);
                }
                LogicalChangeKind::Origin(_) | LogicalChangeKind::Message { .. } => {}
            }
        }

        if !frames.is_empty() {
            let begin = encoder.encode(&PgOutputMessage::Begin {
                final_lsn: rec.lsn,
                commit_time_us: rec.commit_time_us,
                xid,
            })?;
            let commit = encoder.encode(&PgOutputMessage::Commit {
                flags: 0,
                commit_lsn: rec.lsn,
                end_lsn: rec.end_lsn,
                commit_time_us: rec.commit_time_us,
            })?;
            let server_time_us = now_pg_us();
            let push_xlog = |io: &mut ConnIo, payload: Vec<u8>| -> WireResult<()> {
                let body = encode_copy_both_message(&CopyBothMessage::XLogData {
                    wal_start: rec.lsn,
                    wal_end: rec.end_lsn,
                    server_time_us,
                    data: payload,
                });
                io.send(&Backend::CopyData(body))
            };
            push_xlog(&mut io, begin)?;
            for frame in frames {
                push_xlog(&mut io, frame)?;
            }
            push_xlog(&mut io, commit)?;
            sent_any = true;
        }
        *cursor_lsn = (*cursor_lsn).max(rec.end_lsn);
    }
    if sent_any {
        io.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    use super::*;
    use crate::client::WireClient;
    use crate::pgoutput::{PgOutputDecoder, PgOutputMessage, PgOutputTupleValue};
    use crate::repl_proto::{parse_lsn, CopyBothMessage};
    use crate::server::Server;
    use crate::ServerConfig;

    fn write_startup(stream: &mut TcpStream, params: &[(&str, &str)]) {
        let mut body = 196_608u32.to_be_bytes().to_vec();
        for (k, v) in params {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        let len = (body.len() + 4) as u32;
        stream.write_all(&len.to_be_bytes()).expect("startup len");
        stream.write_all(&body).expect("startup body");
        stream.flush().expect("startup flush");
    }

    fn write_msg(stream: &mut TcpStream, tag: u8, body: &[u8]) {
        let len = (body.len() + 4) as u32;
        stream.write_all(&[tag]).expect("tag");
        stream.write_all(&len.to_be_bytes()).expect("len");
        stream.write_all(body).expect("body");
        stream.flush().expect("flush");
    }

    fn write_query(stream: &mut TcpStream, sql: &str) {
        let mut b = sql.as_bytes().to_vec();
        b.push(0);
        write_msg(stream, b'Q', &b);
    }

    fn read_msg(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 5];
        stream.read_exact(&mut hdr).expect("read hdr");
        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        assert!(len >= 4);
        let mut body = vec![0u8; len - 4];
        if !body.is_empty() {
            stream.read_exact(&mut body).expect("read body");
        }
        (hdr[0], body)
    }

    fn read_until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        loop {
            let (tag, body) = read_msg(stream);
            out.push((tag, body));
            if tag == b'Z' {
                return out;
            }
        }
    }

    fn decode_data_row(body: &[u8]) -> Vec<Option<String>> {
        let ncols = i16::from_be_bytes([body[0], body[1]]) as usize;
        let mut pos = 2;
        let mut out = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            let n = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
            pos += 4;
            if n < 0 {
                out.push(None);
            } else {
                let n = n as usize;
                out.push(Some(String::from_utf8(body[pos..pos + n].to_vec()).expect("utf8")));
                pos += n;
            }
        }
        out
    }

    fn connect_plain_repl(addr: SocketAddr, mode: &str) -> TcpStream {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
        write_startup(
            &mut s,
            &[("user", "postgres"), ("database", "postgres"), ("replication", mode)],
        );
        s
    }

    #[test]
    fn physical_replication_startup_stays_rejected() {
        let db = Database::in_memory().expect("db");
        let srv = Server::start(db, ServerConfig::loopback("main")).expect("start");
        let addr = srv.tcp_addr().expect("addr");

        let mut s = connect_plain_repl(addr, "true");
        let (tag, body) = read_msg(&mut s);
        assert_eq!(tag, b'E');
        assert!(body.windows(5).any(|w| w == b"0A000"), "expected 0A000 error");
        srv.shutdown().expect("shutdown");
    }

    #[test]
    fn logical_replication_end_to_end_pgoutput_streaming() {
        let db = Database::in_memory().expect("db");
        let mut cfg = ServerConfig::loopback("main");
        cfg.command_line_gucs.push(("wal_level".into(), "logical".into()));
        let srv = Server::start(db, cfg).expect("start");
        let addr = srv.tcp_addr().expect("addr");

        // Setup tables and publication using normal SQL session.
        let mut sql_client = WireClient::connect_tcp(addr, "postgres", "postgres", None).expect("sql");
        let setup = sql_client
            .simple_query(
                "CREATE TABLE pub_t (id int primary key, name text); \
                 CREATE TABLE unpub_t (id int primary key, name text); \
                 CREATE PUBLICATION pub FOR TABLE pub_t;",
            )
            .expect("setup");
        assert!(setup.error.is_none(), "setup error: {:?}", setup.error);

        // Open replication=database connection.
        let mut repl = connect_plain_repl(addr, "database");
        let startup = read_until_ready(&mut repl);
        assert!(!startup.iter().any(|(t, _)| *t == b'E'), "startup error: {startup:?}");

        // IDENTIFY_SYSTEM.
        write_query(&mut repl, "IDENTIFY_SYSTEM");
        let id_msgs = read_until_ready(&mut repl);
        assert!(!id_msgs.iter().any(|(t, _)| *t == b'E'));
        let id_row = id_msgs
            .iter()
            .find(|(t, _)| *t == b'D')
            .map(|(_, b)| decode_data_row(b))
            .expect("IDENTIFY_SYSTEM row");
        assert_eq!(id_row.len(), 4);
        assert_eq!(id_row[1].as_deref(), Some("1"));
        assert!(parse_lsn(id_row[2].as_deref().unwrap()).is_ok());
        assert_eq!(id_row[3].as_deref(), Some("postgres"));

        // Physical command rejected with 0A000.
        write_query(&mut repl, "BASE_BACKUP");
        let bb_msgs = read_until_ready(&mut repl);
        assert!(bb_msgs.iter().any(|(t, b)| *t == b'E' && b.windows(5).any(|w| w == b"0A000")));

        // CREATE_REPLICATION_SLOT.
        write_query(&mut repl, "CREATE_REPLICATION_SLOT s1 LOGICAL pgoutput");
        let slot_msgs = read_until_ready(&mut repl);
        assert!(!slot_msgs.iter().any(|(t, _)| *t == b'E'), "create slot err: {slot_msgs:?}");
        let slot_row = slot_msgs
            .iter()
            .find(|(t, _)| *t == b'D')
            .map(|(_, b)| decode_data_row(b))
            .expect("slot row");
        assert_eq!(slot_row[0].as_deref(), Some("s1"));
        assert_eq!(slot_row[3].as_deref(), Some("pgoutput"));

        // START_REPLICATION -> CopyBothResponse ('W').
        write_query(
            &mut repl,
            "START_REPLICATION SLOT s1 LOGICAL 0/0 (proto_version '1', publication_names 'pub')",
        );
        let (cb_tag, _) = read_msg(&mut repl);
        assert_eq!(cb_tag, b'W', "expected CopyBothResponse");

        // Commit INSERT, UPDATE, DELETE on published table, plus a write to unpublished table and a ROLLBACK.
        for stmt in [
            "INSERT INTO pub_t VALUES (1, 'alice')",
            "INSERT INTO unpub_t VALUES (99, 'hidden')",
            "UPDATE pub_t SET name = 'alice2' WHERE id = 1",
            "DELETE FROM pub_t WHERE id = 1",
            "BEGIN; INSERT INTO pub_t VALUES (2, 'rolledback'); ROLLBACK",
        ] {
            let dml = sql_client.simple_query(stmt).expect("dml");
            assert!(dml.error.is_none(), "dml error for {stmt}: {:?}", dml.error);
        }

        // Decode pgoutput messages from XLogData ('w') frames.
        let mut decoder = PgOutputDecoder::new(1).expect("decoder");
        let mut decoded = Vec::new();
        let mut last_end_lsn = 0u64;
        while decoded.len() < 10 {
            let (tag, body) = read_msg(&mut repl);
            assert_eq!(tag, b'd', "expected CopyData");
            match decode_copy_both_message(&body).expect("copyboth") {
                CopyBothMessage::XLogData { wal_end, data, .. } => {
                    last_end_lsn = last_end_lsn.max(wal_end);
                    decoded.push(decoder.decode(&data).expect("pgoutput decode"));
                }
                CopyBothMessage::PrimaryKeepalive { .. } => {}
                other => panic!("unexpected copyboth message: {other:?}"),
            }
        }

        // Expect Begin, Relation, Insert, Update, Delete, Commit (and nothing from unpub_t or ROLLBACK).
        assert!(matches!(decoded[0], PgOutputMessage::Begin { .. }));
        assert!(matches!(
            &decoded[1],
            PgOutputMessage::Relation { relation, .. } if relation.name == "pub_t"
        ));
        assert!(matches!(
            &decoded[2],
            PgOutputMessage::Insert { new_tuple, .. }
                if new_tuple == &vec![PgOutputTupleValue::Text("1".into()), PgOutputTupleValue::Text("alice".into())]
        ));
        assert!(matches!(decoded[3], PgOutputMessage::Commit { .. }));
        assert!(matches!(decoded[4], PgOutputMessage::Begin { .. }));
        assert!(matches!(
            &decoded[5],
            PgOutputMessage::Update { new_tuple, .. }
                if new_tuple == &vec![PgOutputTupleValue::Text("1".into()), PgOutputTupleValue::Text("alice2".into())]
        ));
        assert!(matches!(decoded[6], PgOutputMessage::Commit { .. }));
        assert!(matches!(decoded[7], PgOutputMessage::Begin { .. }));
        assert!(matches!(decoded[8], PgOutputMessage::Delete { .. }));
        assert!(matches!(decoded[9], PgOutputMessage::Commit { .. }));

        // Send StandbyStatusUpdate with reply_requested=true and expect PrimaryKeepalive ('k').
        let status = encode_copy_both_message(&CopyBothMessage::StandbyStatusUpdate {
            write_lsn: last_end_lsn,
            flush_lsn: last_end_lsn,
            apply_lsn: last_end_lsn,
            client_time_us: 0,
            reply_requested: true,
        });
        write_msg(&mut repl, b'd', &status);
        let (ktag, kbody) = read_msg(&mut repl);
        assert_eq!(ktag, b'd');
        assert!(matches!(
            decode_copy_both_message(&kbody).expect("keepalive"),
            CopyBothMessage::PrimaryKeepalive { wal_end, .. } if wal_end >= last_end_lsn
        ));

        // Send CopyDone -> exits CopyBoth cleanly back to ReadyForQuery.
        write_msg(&mut repl, b'c', &[]);
        let end_msgs = read_until_ready(&mut repl);
        assert!(end_msgs.iter().any(|(t, _)| *t == b'c'));
        assert!(end_msgs.iter().any(|(t, _)| *t == b'C'));

        // DROP_REPLICATION_SLOT succeeds after CopyDone released active_pid.
        write_query(&mut repl, "DROP_REPLICATION_SLOT s1");
        let drop_msgs = read_until_ready(&mut repl);
        assert!(!drop_msgs.iter().any(|(t, _)| *t == b'E'), "drop err: {drop_msgs:?}");

        // Terminate cleanly.
        write_msg(&mut repl, b'X', &[]);
        let _ = sql_client.terminate();
        srv.shutdown().expect("shutdown");
    }
}
