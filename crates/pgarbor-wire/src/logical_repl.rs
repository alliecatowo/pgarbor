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
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use pgarbor::{BranchRef, Database, Session};
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use pgarbor_common::{BranchId, Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::logical_changes::{commit_lsn_for_seq, unix_ms_to_pg_us, WalLevel};
use pgarbor_core::logical_slots::CreateSlotOptions;
use pgarbor_core::{SessionId, SessionRequest, WalsenderState};

use crate::backend::{Backend, RowField};
use crate::conn_io::ConnIo;
use crate::error::{WireError, WireResult};
use crate::framing::Polled;
use crate::frontend::Frontend;
use crate::repl_proto::{format_lsn, parse_repl_command, ReplCommand, SnapshotAction};
use crate::result_encode;
use crate::session_loop::SharedIo;
use crate::shared::Shared;

#[path = "logical_repl_stream.rs"]
mod logical_repl_stream;
use logical_repl_stream::{idle_slot_timeout_secs, stream_logical_slot, StreamCtx};
#[cfg(test)]
use logical_repl_stream::{
    resolve_wal_sender_timeout, wal_sender_keepalive_interval, DEFAULT_WAL_SENDER_TIMEOUT,
    KEEPALIVE_INTERVAL,
};

/// PG `postgres` database OID.
const POSTGRES_DB_OID: Oid = 5;
/// PG `TEXTOID` used for text-valued replication command result columns.
const TEXT_OID: u32 = 25;
/// PG `INT4OID` used for `timeline` in `IDENTIFY_SYSTEM`.
const INT4_OID: u32 = 23;

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
fn now_pg_us() -> i64 { unix_ms_to_pg_us(now_unix_ms()) }
fn server_int_guc(shared: &Shared, name: &str, default: i64) -> i64 {
    let Some(raw) = shared.server_setting(name) else { return default };
    pgarbor::guc_def::find_def(name).and_then(|d| pgarbor::guc_value::parse_int(d, &raw).ok()).unwrap_or(default)
}
fn max_wal_senders_limit(shared: &Shared) -> usize { server_int_guc(shared, "max_wal_senders", 10).max(0) as usize }
fn max_replication_slots_limit(shared: &Shared) -> usize { server_int_guc(shared, "max_replication_slots", 10).max(0) as usize }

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

#[cfg(test)]
#[path = "logical_repl_tests.rs"]
mod tests;
