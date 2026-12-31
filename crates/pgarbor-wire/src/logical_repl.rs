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
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use pgarbor::{BranchRef, Database, Session};
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use pgarbor_common::{BranchId, Oid, PgError, RelId, Result, Severity, SqlState};
use pgarbor_core::logical_changes::{
    commit_lsn_for_seq, unix_ms_to_pg_us, LogicalChangeKind, LogicalChangeLog, LogicalCommitRecord,
    LogicalColumnValue, LogicalRelation, LogicalTuple, OriginFilter, WalLevel,
};
use pgarbor_core::logical_slots::{CreateSlotOptions, LogicalSlot, StartReplicationOptions};
use pgarbor_core::{SessionId, SessionRequest, WalsenderGuard, WalsenderState};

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
/// Default `wal_sender_timeout` (PostgreSQL 18.7 default: 60000 ms; 0 disables).
const DEFAULT_WAL_SENDER_TIMEOUT: Duration = Duration::from_secs(60);
/// Wait interval between checking for new committed logical changes.
const STREAM_POLL_INTERVAL: Duration = Duration::from_millis(25);

fn resolve_wal_sender_timeout(shared: &Shared) -> Duration {
    shared
        .db
        .server_setting("wal_sender_timeout")
        .and_then(|v| {
            let trimmed = v.trim();
            if trimmed.is_empty() || !trimmed.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            crate::session_loop::parse_pg_duration_ms(trimmed).ok()
        })
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_WAL_SENDER_TIMEOUT)
}

fn wal_sender_keepalive_interval(timeout: Duration) -> Option<Duration> {
    if timeout.is_zero() {
        return None;
    }
    Some((timeout / 2).max(Duration::from_millis(50)).min(KEEPALIVE_INTERVAL))
}

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
fn now_pg_us() -> i64 { unix_ms_to_pg_us(now_unix_ms()) }
fn server_int_guc(shared: &Shared, name: &str, default: i64) -> i64 {
    let Some(raw) = shared.db.server_setting(name) else { return default };
    pgarbor::guc_def::find_def(name).and_then(|d| pgarbor::guc_value::parse_int(d, &raw).ok()).unwrap_or(default)
}
fn max_wal_senders_limit(shared: &Shared) -> usize { server_int_guc(shared, "max_wal_senders", 10).max(0) as usize }
fn max_replication_slots_limit(shared: &Shared) -> usize { server_int_guc(shared, "max_replication_slots", 10).max(0) as usize }
fn idle_slot_timeout_secs(shared: &Shared) -> u64 { server_int_guc(shared, "idle_replication_slot_timeout", 0).max(0) as u64 }
fn wal_keep_size_bytes(shared: &Shared) -> u64 { (server_int_guc(shared, "wal_keep_size", 0).max(0) as u64).saturating_mul(1024 * 1024) }
fn logical_decoding_work_mem_bytes(shared: &Shared) -> usize { (server_int_guc(shared, "logical_decoding_work_mem", 65_536).max(64) as usize).saturating_mul(1024) }

/// Shutdown wakeup bridge for [`crate::shared::Shared`].
///
/// Logical slots and committed row-change records live directly on `Engine` so SQL sessions
/// (in-process and over wire) and walsenders share the exact same state.
pub struct LogicalReplHub {
    wake_mu: Mutex<u64>,
    wake_cv: Condvar,
}

impl LogicalReplHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            wake_mu: Mutex::new(0),
            wake_cv: Condvar::new(),
        })
    }

    /// Wake all waiting walsender streams on server shutdown.
    pub fn notify_all(&self) {
        let mut seq = self.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.wake_cv.notify_all();
    }
}

/// Capture the container `commit_seq` before a SQL statement executes.
pub(crate) fn capture_before_head(shared: &Shared, _session: &Session) -> u64 {
    if shared.config.on_commit.is_none() && !shared.db.engine().has_logical_slots() {
        return 0;
    }
    shared.db.engine().container().commit_seq().0
}

/// Notify replication hooks after a SQL statement or `Sync` finishes.
///
/// Always invokes `ServerConfig::on_commit` when `commit_seq` advanced.
/// Logical row-change capture happens in-executor inside `pgarbor-exec` and is sealed on commit
/// by `Engine::flush_logical_committed()`.
pub(crate) fn after_sql_statement(shared: &Shared, _session: &Session, before_seq: u64, _sql_hint: &str) {
    let engine = shared.db.engine();
    let has_on_commit = shared.config.on_commit.is_some();
    let has_slots = engine.has_logical_slots();
    if !has_on_commit && !has_slots {
        return;
    }
    let after_seq = engine.container().commit_seq().0;
    if after_seq <= before_seq {
        return;
    }
    if let Some(cb) = &shared.config.on_commit {
        cb(after_seq);
    }
    if has_slots {
        engine.flush_logical_committed();
    }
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
    RowField { name: name.to_owned(), table_oid: 0, column_attnum: 0, type_oid: TEXT_OID, type_len: -1, type_mod: -1, format: 0 }
}

fn int4_field(name: &str) -> RowField {
    RowField { name: name.to_owned(), table_oid: 0, column_attnum: 0, type_oid: INT4_OID, type_len: 4, type_mod: -1, format: 0 }
}

fn send_single_row(io: &mut ConnIo, fields: Vec<RowField>, row: Vec<Option<Vec<u8>>>, tag: &str) -> WireResult<()> {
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
    let has_repl_priv = shared
        .db
        .engine()
        .branch_head(&branch_id, POSTGRES_DB_OID)
        .ok()
        .and_then(|head| CatalogSnapshot::load(&head).ok())
        .and_then(|snap| snap.role(session.current_user_oid()).map(|r| r.superuser || r.replication))
        .unwrap_or(false);
    if !has_repl_priv {
        return Err(WireError::Pg(
            PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!(
                    "permission denied to start WAL sender as role \"{}\"",
                    session.user_name()
                ),
            )
            .with_detail("Only roles with the REPLICATION attribute may start logical replication.")
            .with_severity(Severity::Fatal),
        ));
    }
    run_walsender_loop(&shared_io, shared, session, branch_ref, branch_id, db_oid, session_id)
}

struct TempSlotGuard<'a> {
    shared: &'a Shared,
    session_id: SessionId,
}

impl Drop for TempSlotGuard<'_> {
    fn drop(&mut self) {
        self.shared.db.engine().logical_slots().drop_temp_slots_for_session(self.session_id);
    }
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
    let initial_params = session.startup_param_status().unwrap_or_default();
    let mut sql_ctx = crate::session_loop::SessionCtx::new(std::rc::Rc::clone(shared_io), shared, &initial_params);
    let peer = shared_io.borrow().peer().clone();
    let walsender = shared.db.engine().walsenders().try_register(
        WalsenderState {
            pid: session_id, branch: branch_id, usesysid: Some(session.current_user_oid()),
            usename: Some(session.user_name().to_owned()), application_name: session.setting("application_name").unwrap_or_default(),
            client_addr: peer.client_addr(), client_hostname: None, client_port: peer.client_port().or_else(|| peer.is_unix.then_some(-1)),
            backend_start: now_pg_us(), backend_xmin: None, state: "startup".to_owned(),
            sent_lsn: None, write_lsn: None, flush_lsn: None, replay_lsn: None,
            write_lag: None, flush_lag: None, replay_lag: None, sync_priority: 0, sync_state: "async".to_owned(), reply_time: None,
        },
        max_wal_senders_limit(shared),
    ).map_err(|e| WireError::Pg(e.with_severity(Severity::Fatal)))?;
    // Drop order: temporary slots must be torn down before the walsender guard unregisters.
    let _temp_slots = TempSlotGuard { shared, session_id };
    loop {
        if shared.is_stopping() {
            let err = PgError::new(SqlState::ADMIN_SHUTDOWN, "terminating connection due to administrator command")
                .with_severity(Severity::Fatal);
            return Err(WireError::Pg(err));
        }
        let msg = match shared_io.borrow_mut().poll(Some(shared.config.idle_poll))? {
            Polled::Eof => return Ok(()),
            Polled::TimedOut => continue,
            Polled::Ready(m) => m,
        };
        match msg {
            Frontend::Terminate => return Ok(()),
            Frontend::Query(sql) => {
                crate::connection::log_replication_command(shared, session, &sql);
                let parsed = match parse_repl_command(&sql) {
                    Ok(Some(cmd)) => cmd,
                    Ok(None) => { crate::simple_query::handle(&mut sql_ctx, session, &sql)?; continue; }
                    Err(err) => { send_cmd_error(&mut shared_io.borrow_mut(), &err)?; continue; }
                };
                match parsed {
                    ReplCommand::IdentifySystem => {
                        let xlogpos = format_lsn(commit_lsn_for_seq(shared.db.engine().container().commit_seq()));
                        let sysid = format_db_system_id(&shared.db);
                        let dbname = Some(session.database_name().as_bytes().to_vec());
                        send_single_row(
                            &mut shared_io.borrow_mut(),
                            vec![text_field("systemid"), int4_field("timeline"), text_field("xlogpos"), text_field("dbname")],
                            vec![Some(sysid.into_bytes()), Some(b"1".to_vec()), Some(xlogpos.into_bytes()), dbname],
                            "IDENTIFY_SYSTEM",
                        )?;
                    }
                    ReplCommand::Show(name) => match session.setting(&name) {
                        Ok(val) => send_single_row(&mut shared_io.borrow_mut(), vec![text_field(&name)], vec![Some(val.into_bytes())], "SHOW")?,
                        Err(err) => send_cmd_error(&mut shared_io.borrow_mut(), &err)?,
                    },
                    ReplCommand::CreateLogicalSlot { name, temporary, plugin, options } => {
                        let args = CreateLogicalSlotArgs {
                            name,
                            temporary,
                            plugin,
                            export_snapshot: options.snapshot != SnapshotAction::Nothing,
                            two_phase: options.two_phase,
                            failover: options.failover,
                        };
                        match create_logical_slot(shared, session, branch_ref, branch_id, db_oid, args) {
                            Ok(slot_res) => send_single_row(
                                &mut shared_io.borrow_mut(),
                                vec![text_field("slot_name"), text_field("consistent_point"), text_field("snapshot_name"), text_field("output_plugin")],
                                vec![
                                    Some(slot_res.slot.name.into_bytes()),
                                    Some(format_lsn(slot_res.consistent_point_lsn).into_bytes()),
                                    slot_res.snapshot_name.map(String::into_bytes),
                                    Some(slot_res.slot.plugin.into_bytes()),
                                ],
                                "CREATE_REPLICATION_SLOT",
                            )?,
                            Err(err) => send_cmd_error(&mut shared_io.borrow_mut(), &err)?,
                        }
                    }
                    ReplCommand::DropSlot { name, wait: _ } => {
                        match shared.db.engine().logical_slots().drop_slot(&name, Some(session_id)) {
                            Ok(_) => {
                                let mut io = shared_io.borrow_mut();
                                io.send_command_complete("DROP_REPLICATION_SLOT")?;
                                io.send_ready(pgarbor::TxnStatus::Idle)?;
                                io.flush()?;
                            }
                            Err(err) => send_cmd_error(&mut shared_io.borrow_mut(), &err)?,
                        }
                    }
                    ReplCommand::StartLogicalReplication { slot_name, start_lsn, plugin_options } => {
                        let stream_ctx = StreamCtx { shared_io, shared, branch_id, db_oid, walsender: &walsender };
                        stream_logical_slot(&stream_ctx, session_id, &slot_name, start_lsn, &plugin_options)?;
                    }
                }
            }
            Frontend::CopyData(_) | Frontend::CopyDone | Frontend::CopyFail(_) => {}
            _ => {
                let err = PgError::new(SqlState::PROTOCOL_VIOLATION, "unexpected message in replication mode");
                send_cmd_error(&mut shared_io.borrow_mut(), &err)?;
            }
        }
    }
}

struct CreateLogicalSlotArgs {
    name: String,
    temporary: bool,
    plugin: String,
    export_snapshot: bool,
    two_phase: bool,
    failover: bool,
}

struct StreamCtx<'a> {
    shared_io: &'a SharedIo,
    shared: &'a Shared,
    branch_id: BranchId,
    db_oid: Oid,
    walsender: &'a WalsenderGuard,
}

fn create_logical_slot(
    shared: &Shared,
    session: &Session,
    branch_ref: &BranchRef,
    _branch_id: BranchId,
    db_oid: Oid,
    args: CreateLogicalSlotArgs,
) -> Result<pgarbor_core::logical_slots::CreateSlotResult> {
    let wal_level = session
        .setting("wal_level")
        .ok()
        .and_then(|s| WalLevel::parse(&s).ok())
        .unwrap_or(WalLevel::Minimal);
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
        internal: false,
        autovacuum: false,
    };
    let engine = shared.db.engine();
    engine.logical_slots().invalidate_idle_slots(now_unix_ms(), idle_slot_timeout_secs(shared));
    let handle = engine.attach_session(&req)?;
    let opts = CreateSlotOptions {
        name: args.name, plugin: args.plugin, temporary: args.temporary,
        two_phase: args.two_phase, failover: args.failover, export_snapshot: args.export_snapshot,
        wal_level, ..CreateSlotOptions::new("", "")
    };
    let created = engine.logical_slots().create_slot_with_limit(
        engine, &handle, &opts, engine.logical_change_log(),
        Some(Duration::from_secs(5)), Some(max_replication_slots_limit(shared)),
    );
    drop(handle);
    created
}

fn stream_logical_slot(
    ctx: &StreamCtx<'_>,
    session_id: SessionId,
    slot_name: &str,
    start_lsn: u64,
    plugin_options: &[(String, String)],
) -> WireResult<()> {
    let pg_opts = match PgOutputOptions::parse(plugin_options) {
        Ok(o) => o,
        Err(err) => return send_cmd_error(&mut ctx.shared_io.borrow_mut(), &err),
    };
    let origin_filter = match pg_opts.origin {
        crate::pgoutput::OriginMode::Any => OriginFilter::Any,
        crate::pgoutput::OriginMode::None => OriginFilter::None,
    };
    let start_opts = StartReplicationOptions {
        slot_name: slot_name.to_owned(), start_lsn, origin_filter, session_id, plugin_options: plugin_options.to_vec(),
    };
    let engine = ctx.shared.db.engine();
    engine.logical_slots().invalidate_idle_slots(now_unix_ms(), idle_slot_timeout_secs(ctx.shared));
    let (slot, backlog) = match engine.logical_slots().start_replication(&start_opts, engine.logical_change_log()) {
        Ok(pair) => pair,
        Err(err) => return send_cmd_error(&mut ctx.shared_io.borrow_mut(), &err),
    };

    ctx.walsender.update_state("streaming");
    let result = stream_copy_both_loop(ctx, &slot, backlog, pg_opts, start_lsn, origin_filter);
    let _ = engine.logical_slots().stop_replication(slot_name, session_id);
    ctx.walsender.update_state("startup");
    result
}

fn stream_copy_both_loop(
    ctx: &StreamCtx<'_>,
    slot: &LogicalSlot,
    backlog: Vec<LogicalCommitRecord>,
    pg_opts: PgOutputOptions,
    start_lsn: u64,
    origin_filter: OriginFilter,
) -> WireResult<()> {
    {
        let mut io = ctx.shared_io.borrow_mut();
        io.send(&Backend::CopyBothResponse(CopyResponse { overall_format: 0, column_formats: Vec::new() }))?;
        io.flush()?;
    }

    let pub_filter = PubFilter { names: pg_opts.publication_names.clone() };
    let mut encoder = PgOutputEncoder::new(pg_opts);
    let mut cursor_lsn = if start_lsn == 0 { slot.confirmed_flush_lsn } else { start_lsn };

    send_commits(ctx, &mut encoder, &pub_filter, backlog, &mut cursor_lsn)?;

    let timeout = resolve_wal_sender_timeout(ctx.shared);
    let keepalive_interval = wal_sender_keepalive_interval(timeout);
    let mut last_keepalive = pgarbor_common::time::Instant::now();
    let mut last_activity = last_keepalive;
    let engine = ctx.shared.db.engine();
    while !ctx.shared.is_stopping() {
        let wake_seq = engine.logical_wake_seq();
        let next_commits = engine.logical_change_log().commits_since(ctx.branch_id, ctx.db_oid, cursor_lsn, origin_filter);
        if !next_commits.is_empty() {
            send_commits(ctx, &mut encoder, &pub_filter, next_commits, &mut cursor_lsn)?;
        }

        if !timeout.is_zero() && last_activity.elapsed() >= timeout {
            ctx.shared.db.server_log("LOG:  terminating walsender process due to replication timeout");
            return Err(WireError::Closed);
        }

        // Poll client for StandbyStatusUpdate ('r'), HotStandbyFeedback ('h'), CopyDone ('c'), Terminate ('X').
        let poll_timeout = keepalive_interval.map_or(STREAM_POLL_INTERVAL, |k| STREAM_POLL_INTERVAL.min(k));
        let polled = ctx.shared_io.borrow_mut().poll(Some(poll_timeout))?;
        match polled {
            Polled::Ready(Frontend::CopyData(data)) => match decode_copy_both_message(&data) {
                Ok(CopyBothMessage::StandbyStatusUpdate { write_lsn, flush_lsn, apply_lsn, reply_requested, .. }) => {
                    last_activity = pgarbor_common::time::Instant::now();
                    ctx.walsender.update_lsns(write_lsn, flush_lsn, apply_lsn, Some(now_pg_us()));
                    if flush_lsn > 0 {
                        let _ = engine.logical_slots().advance_confirmed_flush(&slot.name, flush_lsn, Some(flush_lsn));
                        if let Some(min_lsn) = engine.logical_slots().min_restart_lsn(ctx.branch_id, ctx.db_oid) {
                            engine.logical_change_log().truncate_before_with_keep_bytes(ctx.branch_id, ctx.db_oid, min_lsn, wal_keep_size_bytes(ctx.shared));
                        }
                    }
                    if reply_requested {
                        send_keepalive(ctx.shared_io, ctx.shared, cursor_lsn, false)?;
                        last_keepalive = pgarbor_common::time::Instant::now();
                    }
                }
                Ok(CopyBothMessage::HotStandbyFeedback { .. }) => {
                    last_activity = pgarbor_common::time::Instant::now();
                }
                Ok(_) => {}
                Err(err) => return Err(WireError::Pg(err)),
            },
            Polled::Ready(Frontend::CopyDone) => {
                let mut io = ctx.shared_io.borrow_mut();
                io.send(&Backend::CopyDone)?;
                io.send_command_complete("COPY 0")?;
                io.send_ready(pgarbor::TxnStatus::Idle)?;
                io.flush()?;
                return Ok(());
            }
            Polled::Ready(Frontend::Terminate) | Polled::Eof => return Ok(()),
            Polled::Ready(_) => {}
            Polled::TimedOut => {
                if !timeout.is_zero() && last_activity.elapsed() >= timeout {
                    ctx.shared.db.server_log("LOG:  terminating walsender process due to replication timeout");
                    return Err(WireError::Closed);
                }
                if let Some(interval) = keepalive_interval
                    && last_keepalive.elapsed() >= interval
                {
                    let reply_requested = !timeout.is_zero() && last_activity.elapsed() >= timeout / 2;
                    send_keepalive(ctx.shared_io, ctx.shared, cursor_lsn, reply_requested)?;
                    last_keepalive = pgarbor_common::time::Instant::now();
                } else {
                    let _ = engine.wait_for_logical_event(wake_seq, poll_timeout);
                }
            }
        }
    }
    Ok(())
}

fn send_keepalive(shared_io: &SharedIo, shared: &Shared, cursor_lsn: u64, reply_requested: bool) -> WireResult<()> {
    let wal_end = commit_lsn_for_seq(shared.db.engine().container().commit_seq()).max(cursor_lsn);
    let body = encode_copy_both_message(&CopyBothMessage::PrimaryKeepalive {
        wal_end, server_time_us: now_pg_us(), reply_requested,
    });
    let mut io = shared_io.borrow_mut();
    io.send(&Backend::CopyData(body))?;
    io.flush()
}

fn push_rel_if_changed(
    pending_rels: &HashMap<RelId, PgOutputRelation>,
    rel_id: RelId,
    encoder: &mut PgOutputEncoder,
    frames: &mut Vec<Vec<u8>>,
) -> Result<()> {
    if let Some(rel) = pending_rels.get(&rel_id)
        && let Some(rbytes) = encoder.encode_relation_if_changed(rel.clone())?
    {
        frames.push(rbytes);
    }
    Ok(())
}

fn send_commits(
    ctx: &StreamCtx<'_>,
    encoder: &mut PgOutputEncoder,
    pub_filter: &PubFilter,
    commits: Vec<LogicalCommitRecord>,
    cursor_lsn: &mut u64,
) -> WireResult<()> {
    if commits.is_empty() {
        return Ok(());
    }
    let cat_snap = ctx.shared.db.engine().branch_head(&ctx.branch_id, ctx.db_oid).ok()
        .and_then(|head| CatalogSnapshot::load(&head).ok());

    let work_mem = logical_decoding_work_mem_bytes(ctx.shared);
    let mut io = ctx.shared_io.borrow_mut();
    let mut sent_any = false;
    for rec in commits {
        if LogicalChangeLog::exceeds_work_mem(&rec, work_mem) {
            let size_bytes = if rec.encoded_bytes == 0 {
                LogicalCommitRecord::compute_encoded_bytes(rec.origin.as_ref(), &rec.changes)
            } else {
                rec.encoded_bytes
            };
            ctx.shared.db.server_log(&format!(
                "LOG:  logical decoding commit exceeds logical_decoding_work_mem ({size_bytes} bytes > {work_mem} bytes)"
            ));
        }
        let mut pending_rels: HashMap<RelId, PgOutputRelation> = HashMap::new();
        let mut frames: Vec<Vec<u8>> = Vec::new();
        let xid = u32::try_from(rec.xid).unwrap_or(u32::MAX);

        for ev in &rec.changes {
            match &ev.kind {
                LogicalChangeKind::Relation(rel) => { pending_rels.insert(rel.rel_id, to_pgoutput_relation(rel)); }
                LogicalChangeKind::Insert { rel_id, new_tuple } => {
                    if !pub_filter.allows(cat_snap.as_ref(), *rel_id, PubOp::Insert) { continue; }
                    push_rel_if_changed(&pending_rels, *rel_id, encoder, &mut frames)?;
                    frames.push(encoder.encode(&PgOutputMessage::Insert {
                        stream_xid: None, rel_id: *rel_id, new_tuple: to_pgoutput_tuple(new_tuple),
                    })?);
                }
                LogicalChangeKind::Update { rel_id, old_key, old_tuple, new_tuple } => {
                    if !pub_filter.allows(cat_snap.as_ref(), *rel_id, PubOp::Update) { continue; }
                    push_rel_if_changed(&pending_rels, *rel_id, encoder, &mut frames)?;
                    frames.push(encoder.encode(&PgOutputMessage::Update {
                        stream_xid: None, rel_id: *rel_id,
                        old_key: old_key.as_ref().map(to_pgoutput_tuple),
                        old_tuple: old_tuple.as_ref().map(to_pgoutput_tuple),
                        new_tuple: to_pgoutput_tuple(new_tuple),
                    })?);
                }
                LogicalChangeKind::Delete { rel_id, old_key, old_tuple } => {
                    if !pub_filter.allows(cat_snap.as_ref(), *rel_id, PubOp::Delete) { continue; }
                    push_rel_if_changed(&pending_rels, *rel_id, encoder, &mut frames)?;
                    frames.push(encoder.encode(&PgOutputMessage::Delete {
                        stream_xid: None, rel_id: *rel_id,
                        old_key: old_key.as_ref().map(to_pgoutput_tuple),
                        old_tuple: old_tuple.as_ref().map(to_pgoutput_tuple),
                    })?);
                }
                LogicalChangeKind::Truncate { rel_ids, cascade, restart_identity } => {
                    let allowed: Vec<Oid> = rel_ids.iter().copied()
                        .filter(|&id| pub_filter.allows(cat_snap.as_ref(), id, PubOp::Truncate)).collect();
                    if allowed.is_empty() { continue; }
                    for &id in &allowed { push_rel_if_changed(&pending_rels, id, encoder, &mut frames)?; }
                    let mut options = 0u8;
                    if *cascade { options |= TRUNCATE_CASCADE; }
                    if *restart_identity { options |= TRUNCATE_RESTART_IDENTITY; }
                    frames.push(encoder.encode(&PgOutputMessage::Truncate { stream_xid: None, options, rel_ids: allowed })?);
                }
                LogicalChangeKind::Origin(_) | LogicalChangeKind::Message { .. } => {}
            }
        }

        if !frames.is_empty() {
            let begin = encoder.encode(&PgOutputMessage::Begin {
                final_lsn: rec.lsn, commit_time_us: rec.commit_time_us, xid,
            })?;
            let commit = encoder.encode(&PgOutputMessage::Commit {
                flags: 0, commit_lsn: rec.lsn, end_lsn: rec.end_lsn, commit_time_us: rec.commit_time_us,
            })?;
            let server_time_us = now_pg_us();
            let push_xlog = |io: &mut ConnIo, payload: Vec<u8>| -> WireResult<()> {
                let body = encode_copy_both_message(&CopyBothMessage::XLogData {
                    wal_start: rec.lsn, wal_end: rec.end_lsn, server_time_us, data: payload,
                });
                io.send(&Backend::CopyData(body))
            };
            push_xlog(&mut io, begin)?;
            for frame in frames { push_xlog(&mut io, frame)?; }
            push_xlog(&mut io, commit)?;
            sent_any = true;
        }
        *cursor_lsn = (*cursor_lsn).max(rec.end_lsn);
    }
    if sent_any {
        io.flush()?;
    }
    if *cursor_lsn > 0 {
        ctx.walsender.update_sent_lsn(*cursor_lsn);
    }
    Ok(())
}

#[cfg(test)]
#[path = "logical_repl_tests.rs"]
mod tests;
