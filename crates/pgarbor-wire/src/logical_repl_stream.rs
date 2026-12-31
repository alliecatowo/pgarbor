//! Streaming loop and `pgoutput` encoding for logical replication walsenders.
use std::collections::HashMap;
use std::time::Duration;

use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_common::{BranchId, Oid, RelId, Result};
use pgarbor_core::logical_changes::{
    commit_lsn_for_seq, LogicalChangeKind, LogicalChangeLog, LogicalCommitRecord,
    LogicalColumnValue, LogicalRelation, LogicalTuple, OriginFilter,
};
use pgarbor_core::logical_slots::{LogicalSlot, StartReplicationOptions};
use pgarbor_core::{SessionId, WalsenderGuard};

use crate::backend::{Backend, CopyResponse};
use crate::conn_io::ConnIo;
use crate::error::{WireError, WireResult};
use crate::framing::Polled;
use crate::frontend::Frontend;
use crate::pgoutput::{
    PgOutputColumn, PgOutputEncoder, PgOutputMessage, PgOutputOptions, PgOutputRelation,
    PgOutputTupleValue, TRUNCATE_CASCADE, TRUNCATE_RESTART_IDENTITY,
};
use crate::repl_proto::{decode_copy_both_message, encode_copy_both_message, CopyBothMessage};
use crate::session_loop::SharedIo;
use crate::shared::Shared;

use super::{now_pg_us, now_unix_ms, send_cmd_error, server_int_guc};

/// Keepalive idle interval during `START_REPLICATION`.
pub(super) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// Default `wal_sender_timeout` (PostgreSQL 18.7 default: 60000 ms; 0 disables).
pub(super) const DEFAULT_WAL_SENDER_TIMEOUT: Duration = Duration::from_secs(60);
/// Wait interval between checking for new committed logical changes.
const STREAM_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn resolve_wal_sender_timeout(shared: &Shared) -> Duration {
    shared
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

pub(super) fn wal_sender_keepalive_interval(timeout: Duration) -> Option<Duration> {
    if timeout.is_zero() {
        return None;
    }
    Some((timeout / 2).max(Duration::from_millis(50)).min(KEEPALIVE_INTERVAL))
}

pub(super) fn idle_slot_timeout_secs(shared: &Shared) -> u64 {
    server_int_guc(shared, "idle_replication_slot_timeout", 0).max(0) as u64
}

fn wal_keep_size_bytes(shared: &Shared) -> u64 {
    (server_int_guc(shared, "wal_keep_size", 0).max(0) as u64).saturating_mul(1024 * 1024)
}

fn logical_decoding_work_mem_bytes(shared: &Shared) -> usize {
    (server_int_guc(shared, "logical_decoding_work_mem", 65_536).max(64) as usize).saturating_mul(1024)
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

pub(super) struct StreamCtx<'a> {
    pub(super) shared_io: &'a SharedIo,
    pub(super) shared: &'a Shared,
    pub(super) branch_id: BranchId,
    pub(super) db_oid: Oid,
    pub(super) walsender: &'a WalsenderGuard,
}

pub(super) fn stream_logical_slot(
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
