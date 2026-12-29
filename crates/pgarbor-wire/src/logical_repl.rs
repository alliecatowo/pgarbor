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
    commit_lsn_for_seq, unix_ms_to_pg_us, LogicalChangeKind, LogicalCommitRecord, LogicalRelation,
    LogicalTuple, LogicalColumnValue, OriginFilter, WalLevel,
};
use pgarbor_core::logical_slots::{CreateSlotOptions, LogicalSlot, StartReplicationOptions};
use pgarbor_core::{SessionRequest, SessionId};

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
    let result = run_walsender_loop(&shared_io, shared, session, branch_ref, branch_id, db_oid, session_id);
    shared.db.engine().logical_slots().drop_temp_slots_for_session(session_id);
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
                        match shared.db.engine().logical_slots().drop_slot(&name, Some(session_id)) {
                            Ok(_) => {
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
    _branch_id: BranchId,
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
        internal: false,
        autovacuum: false,
    };
    let engine = shared.db.engine();
    let handle = engine.attach_session(&req)?;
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
    let created = engine.logical_slots().create_slot(
        engine,
        &handle,
        &opts,
        engine.logical_change_log(),
        Some(Duration::from_secs(5)),
    );
    drop(handle);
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
    let engine = shared.db.engine();
    let (slot, backlog) = match engine
        .logical_slots()
        .start_replication(&start_opts, engine.logical_change_log())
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
    let _ = engine.logical_slots().stop_replication(slot_name, session_id);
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
    let engine = shared.db.engine();
    while !shared.is_stopping() {
        let wake_seq = engine.logical_wake_seq();
        let next_commits = engine.logical_change_log().commits_since(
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
                            let _ = engine.logical_slots().advance_confirmed_flush(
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
                    let _ = engine.wait_for_logical_event(wake_seq, STREAM_POLL_INTERVAL);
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
    fn unprivileged_role_cannot_start_logical_walsender() {
        let db = Database::in_memory().expect("db");
        {
            let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("seed");
            s.simple_query("CREATE ROLE lowpriv LOGIN; CREATE ROLE replpriv LOGIN REPLICATION;")
                .expect("roles");
            s.close();
        }
        let srv = Server::start(db, ServerConfig::loopback("main")).expect("start");
        let addr = srv.tcp_addr().expect("addr");

        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
        write_startup(
            &mut s,
            &[("user", "lowpriv"), ("database", "postgres"), ("replication", "database")],
        );
        let mut saw_denied = false;
        for _ in 0..32 {
            let (tag, body) = read_msg(&mut s);
            if tag == b'E' {
                assert!(body.windows(5).any(|w| w == b"42501"), "expected 42501, got {body:?}");
                saw_denied = true;
                break;
            }
        }
        assert!(saw_denied, "expected lowpriv walsender to be rejected with 42501");

        // Role with REPLICATION attribute succeeds.
        let mut r = TcpStream::connect(addr).expect("connect replpriv");
        r.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
        write_startup(
            &mut r,
            &[("user", "replpriv"), ("database", "postgres"), ("replication", "database")],
        );
        let startup = read_until_ready(&mut r);
        assert!(!startup.iter().any(|(t, _)| *t == b'E'), "replpriv startup failed: {startup:?}");
        write_msg(&mut r, b'X', &[]);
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
