//! Replication follower protocol session (`run_follower_session` and `build_hello`).
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgarbor::{Database, OpenOptions, VerifyLevel};
use pgarbor_common::{PageId, PgError, Result, SqlState};
use pgarbor_storage::format::consts::FEATURE_ENCRYPTED_PAGES;
use pgarbor_storage::format::{
    decode_page, file_len_for, is_valid_page_size, page_offset, SUPERBLOCK_SLOT_SIZE,
};
use pgarbor_storage::io::{parent_dir, sibling_path, OpenMode, OsVfs, Vfs};

use crate::meta::{diverged_err, read_identity};
use crate::protocol::{
    protocol_err, recv_repl_frame, recv_repl_frame_poll, send_repl_frame, AckMsg, CommitBatchMsg,
    HelloMsg, ReplFrame, WelcomeMsg, MODE_FULL,
};
use crate::reclaim::{decode_superblock_slot, read_active_slot_from_file};
use crate::{StandbyConfig, REPL_MAGIC, REPL_PROTOCOL_VERSION};

use super::{
    append_history_file, write_sidecar, StandbyNode, StandbyReadServer, StandbyShared,
    StandbySidecar, MAX_STANDBY_HISTORY_IN_MEM,
};
use pgarbor_wire::ServerConfig;

impl StandbyNode {
    /// Open or refresh the read-only SQL server unless `hot_standby` is `off`.
    pub(super) fn open_or_refresh_read_server(
        shared: &Arc<StandbyShared>,
        cfg: &StandbyConfig,
    ) -> Result<()> {
        if !cfg.hot_standby {
            return Ok(());
        }
        let open_opts = OpenOptions {
            read_only: true,
            verify: VerifyLevel::Roots,
            ..OpenOptions::default()
        };
        let db = Database::open(&shared.data_path, open_opts)?;
        if (db.engine().container().superblock().feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
            return Err(PgError::unimplemented(
                "REPL-ENC",
                "streaming replication is unsupported on encrypted databases",
            ));
        }
        let mut slot = shared.read_server.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(srv) = slot.as_ref() {
            srv.swap_db(db)?;
        } else {
            let branch = db
                .engine()
                .branches()
                .default_branch()?
                .map(|r| r.name)
                .unwrap_or_else(|| "main".to_string());
            let mut scfg = ServerConfig::loopback(&branch).with_tcp(&cfg.read_host, cfg.read_port);
            scfg.auth = cfg.auth;
            scfg.max_connections = cfg.max_connections;
            scfg.allow_nonloopback = cfg.allow_nonloopback;
            let srv = StandbyReadServer::start(db, scfg)?;
            *slot = Some(srv);
        }
        Ok(())
    }
}

const REPL_TEMP_SUFFIX: &str = ".repl-tmp";
const MAX_PENDING_BATCH_PAGES: usize = 65_536;
const MAX_PENDING_BATCH_BYTES: usize = 256 * 1024 * 1024;
const FOLLOWER_POLL_MAX: Duration = Duration::from_millis(200);
const SLEEP_SLICE_MAX: Duration = Duration::from_millis(50);

/// Sleep for `duration` in `<= 50ms` slices, returning `false` early if `stop` is set.
pub(super) fn sleep_interruptible(stop: &AtomicBool, duration: Duration) -> bool {
    if duration.is_zero() {
        return !stop.load(Ordering::Acquire);
    }
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Acquire) {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else { return true };
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(SLEEP_SLICE_MAX));
    }
    false
}

/// Sleep for `recovery_min_apply_delay` while periodically sending keepalive `Ack` frames with
/// the already-applied position so large apply delays do not trip the primary's `io_timeout`.
fn sleep_with_keepalive(
    stop: &AtomicBool,
    duration: Duration,
    status_interval: Duration,
    stream: &mut TcpStream,
    shared: &Arc<StandbyShared>,
    standby_id: [u8; 16],
) -> Result<bool> {
    if duration.is_zero() {
        return Ok(!stop.load(Ordering::Acquire));
    }
    let ack_every = if status_interval.is_zero() {
        Duration::from_secs(1)
    } else {
        status_interval.min(Duration::from_secs(1))
    };
    let deadline = Instant::now() + duration;
    let mut last_ack = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else { return Ok(true) };
        if remaining.is_zero() {
            return Ok(true);
        }
        std::thread::sleep(remaining.min(SLEEP_SLICE_MAX));
        if last_ack.elapsed() >= ack_every && !stop.load(Ordering::Acquire) {
            send_periodic_status_ack(stream, shared, standby_id)?;
            last_ack = Instant::now();
        }
    }
    Ok(false)
}

fn follower_poll_timeout(cfg: &StandbyConfig) -> Duration {
    let mut t = FOLLOWER_POLL_MAX;
    if !cfg.wal_receiver_timeout.is_zero() {
        t = t.min(cfg.wal_receiver_timeout);
    }
    if !cfg.wal_receiver_status_interval.is_zero() {
        t = t.min(cfg.wal_receiver_status_interval);
    }
    t.max(Duration::from_millis(1))
}

fn build_hello(data_path: &Path, standby_id: [u8; 16], allow_full_copy: bool) -> Result<HelloMsg> {
    if !data_path.exists() {
        return Ok(HelloMsg {
            protocol_version: REPL_PROTOCOL_VERSION,
            standby_id,
            has_state: false,
            db_uuid: [0u8; 16],
            writer_id: [0u8; 16],
            writer_epoch: 0,
            page_generation: 0,
            commit_seq: 0,
            page_count: 0,
            allow_full_copy,
        });
    }
    let db = Database::open(data_path, OpenOptions { read_only: true, verify: VerifyLevel::Roots, ..OpenOptions::default() })?;
    if (db.engine().container().superblock().feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(PgError::unimplemented(
            "REPL-ENC",
            "streaming replication is unsupported on encrypted databases",
        ));
    }
    let id = read_identity(&db)?;
    Ok(HelloMsg {
        protocol_version: REPL_PROTOCOL_VERSION,
        standby_id,
        has_state: true,
        db_uuid: id.db_uuid,
        writer_id: id.writer_id,
        writer_epoch: id.writer_epoch,
        page_generation: id.page_generation,
        commit_seq: id.commit_seq,
        page_count: id.page_count,
        allow_full_copy,
    })
}

struct ApplyState {
    is_full: bool,
    cur_slot: usize,
    cur_seq: u64,
    cur_page_count: u64,
}

fn validate_commit_batch(
    batch: &CommitBatchMsg,
    welcome: &WelcomeMsg,
    pending_len: usize,
    state: &ApplyState,
) -> Result<()> {
    let sb = decode_superblock_slot(&batch.superblock_image)?
        .ok_or_else(|| PgError::corruption("CommitBatch carries empty superblock"))?;
    if (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(PgError::unimplemented(
            "REPL-ENC",
            "streaming replication is unsupported on encrypted databases",
        ));
    }
    if sb.db_uuid.0 != welcome.db_uuid || sb.page_size != welcome.page_size {
        return Err(diverged_err("CommitBatch superblock identity mismatch"));
    }
    if sb.commit_seq.0 != batch.commit_seq || sb.page_count != batch.page_count {
        return Err(PgError::corruption("CommitBatch header disagrees with superblock image"));
    }
    if pending_len as u64 != batch.pages_sent {
        return Err(protocol_err(format!(
            "CommitBatch pages_sent mismatch: expected {}, received {}",
            batch.pages_sent,
            pending_len
        )));
    }
    if !state.is_full && batch.commit_seq < state.cur_seq {
        return Err(diverged_err(format!(
            "CommitBatch commit_seq {} regressed below applied {}",
            batch.commit_seq, state.cur_seq
        )));
    }
    if !state.is_full && batch.page_count < state.cur_page_count {
        return Err(diverged_err(format!(
            "CommitBatch page_count {} regressed below applied {}",
            batch.page_count, state.cur_page_count
        )));
    }
    let mut prev_hseq = 0u64;
    for h in &batch.history_entries {
        if h.commit_seq > batch.commit_seq
            || h.data_root > batch.page_count
            || h.directory_root > batch.page_count
        {
            return Err(PgError::corruption("history entry references out-of-range commit or root"));
        }
        if h.extra_databases.iter().any(|&(_, r)| r > batch.page_count) {
            return Err(PgError::corruption(
                "history entry references out-of-range extra database root",
            ));
        }
        if h.commit_seq < prev_hseq {
            return Err(PgError::corruption("history entries out of commit order"));
        }
        prev_hseq = h.commit_seq;
    }
    Ok(())
}

fn apply_commit_batch_pages(
    data_path: &Path,
    welcome: &WelcomeMsg,
    batch: &CommitBatchMsg,
    pending_pages: &mut Vec<(u64, Vec<u8>)>,
    state: &mut ApplyState,
) -> Result<usize> {
    if state.is_full {
        let tmp = sibling_path(data_path, REPL_TEMP_SUFFIX);
        let f = OsVfs
            .open(&tmp, OpenMode::CreateTruncate)
            .map_err(|e| PgError::io("standby temp file create", &e))?;
        for (pid, raw) in pending_pages.drain(..) {
            if pid > batch.page_count {
                return Err(PgError::corruption("streamed page id exceeds CommitBatch page_count"));
            }
            f.write_all_at(page_offset(welcome.page_size, PageId(pid)), &raw)
                .map_err(|e| PgError::io("standby temp page write", &e))?;
        }
        let target_len = file_len_for(welcome.page_size, batch.page_count);
        f.set_len(target_len).map_err(|e| PgError::io("standby temp set_len", &e))?;
        f.sync_data().map_err(|e| PgError::io("standby temp page sync", &e))?;
        f.write_all_at(0, &batch.superblock_image)
            .map_err(|e| PgError::io("standby temp superblock write", &e))?;
        f.write_all_at(SUPERBLOCK_SLOT_SIZE as u64, &[0u8; SUPERBLOCK_SLOT_SIZE])
            .map_err(|e| PgError::io("standby temp slot 1 zero", &e))?;
        f.sync_all().map_err(|e| PgError::io("standby temp sync_all", &e))?;
        drop(f);
        let data_dir = parent_dir(data_path);
        if crate::object_store::remove_stale_wal_sidecars(data_path)? {
            OsVfs
                .sync_dir(&data_dir)
                .map_err(|e| PgError::io("standby dir sync after wal unlink", &e))?;
        }
        OsVfs
            .rename(&tmp, data_path)
            .map_err(|e| PgError::io("standby atomic rename", &e))?;
        let _ = crate::object_store::remove_stale_wal_sidecars(data_path)?;
        OsVfs
            .sync_dir(&data_dir)
            .map_err(|e| PgError::io("standby dir sync", &e))?;
        state.is_full = false;
        Ok(0usize)
    } else {
        let f = OsVfs
            .open(data_path, OpenMode::ReadWrite)
            .map_err(|e| PgError::io("standby open for append", &e))?;
        for (pid, raw) in pending_pages.drain(..) {
            if pid <= state.cur_page_count || pid > batch.page_count {
                return Err(PgError::corruption("incremental page id out of allowed range"));
            }
            f.write_all_at(page_offset(welcome.page_size, PageId(pid)), &raw)
                .map_err(|e| PgError::io("standby page write", &e))?;
        }
        let target_len = file_len_for(welcome.page_size, batch.page_count);
        f.set_len(target_len).map_err(|e| PgError::io("standby set_len", &e))?;
        f.sync_data().map_err(|e| PgError::io("standby page sync", &e))?;
        let slot = 1 - state.cur_slot;
        let slot_off = (slot * SUPERBLOCK_SLOT_SIZE) as u64;
        f.write_all_at(slot_off, &batch.superblock_image)
            .map_err(|e| PgError::io("standby superblock write", &e))?;
        f.sync_data().map_err(|e| PgError::io("standby superblock sync", &e))?;
        Ok(slot)
    }
}

pub(super) fn run_follower_session(
    shared: &Arc<StandbyShared>,
    cfg: &StandbyConfig,
    primary_addr: &str,
    standby_id: [u8; 16],
) -> Result<()> {
    let mut stream = TcpStream::connect(primary_addr)
        .map_err(|e| PgError::io(&format!("could not connect to primary \"{primary_addr}\""), &e))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(cfg.io_timeout));
    let _ = stream.set_write_timeout(Some(cfg.io_timeout));

    stream.write_all(&REPL_MAGIC).map_err(|e| PgError::io("replication greeting write", &e))?;
    stream.flush().map_err(|e| PgError::io("replication greeting flush", &e))?;
    let mut reply_magic = [0u8; 8];
    stream.read_exact(&mut reply_magic).map_err(|e| PgError::io("replication greeting read", &e))?;
    if reply_magic != REPL_MAGIC {
        return Err(protocol_err("primary returned invalid replication magic"));
    }

    if let Some(token) = cfg.auth_token.as_ref() {
        send_repl_frame(&mut stream, &ReplFrame::Auth { token: token.as_bytes().to_vec() })?;
        stream.flush().map_err(|e| PgError::io("replication auth flush", &e))?;
    }
    let hello = build_hello(&shared.data_path, standby_id, cfg.allow_full_copy)?;
    send_repl_frame(&mut stream, &ReplFrame::Hello(hello.clone()))?;
    stream.flush().map_err(|e| PgError::io("replication hello flush", &e))?;

    let welcome = match recv_repl_frame(&mut stream)? {
        Some(ReplFrame::Welcome(w)) => w,
        Some(ReplFrame::Error { sqlstate, message }) => {
            let code = SqlState::from_code(&sqlstate).unwrap_or(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
            return Err(PgError::new(code, message));
        }
        Some(_) => return Err(protocol_err("expected Welcome frame from primary")),
        None => return Err(PgError::io("primary closed connection during handshake", &io::Error::from(io::ErrorKind::UnexpectedEof))),
    };
    if welcome.protocol_version != REPL_PROTOCOL_VERSION {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("unsupported primary replication version {}", welcome.protocol_version),
        ));
    }
    if !is_valid_page_size(welcome.page_size) {
        return Err(PgError::corruption(format!("invalid primary page size {}", welcome.page_size)));
    }

    let mut state = if welcome.mode != MODE_FULL && shared.data_path.exists() {
        let (slot, sb) = read_active_slot_from_file(&shared.data_path)?;
        if sb.db_uuid.0 != welcome.db_uuid || sb.page_size != welcome.page_size {
            return Err(diverged_err("standby file identity does not match primary Welcome"));
        }
        ApplyState {
            is_full: false,
            cur_slot: slot,
            cur_seq: sb.commit_seq.0,
            cur_page_count: sb.page_count,
        }
    } else {
        ApplyState { is_full: true, cur_slot: 0, cur_seq: 0, cur_page_count: 0 }
    };

    {
        let mut st = shared.status.lock().unwrap_or_else(|e| e.into_inner());
        st.connected = true;
        st.db_uuid = welcome.db_uuid;
        st.writer_id = welcome.writer_id;
        st.writer_epoch = welcome.writer_epoch;
        st.page_generation = welcome.page_generation;
    }

    let mut pending_pages: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut pending_bytes: usize = 0;
    let poll_timeout = follower_poll_timeout(cfg);
    let _ = stream.set_read_timeout(Some(poll_timeout));
    let mut last_recv = std::time::Instant::now();
    let mut last_status = std::time::Instant::now();
    while !shared.stop.load(Ordering::Acquire) {
        let frame = match recv_repl_frame_poll(&mut stream) {
            Ok(Some(Some(f))) => {
                last_recv = std::time::Instant::now();
                f
            }
            Ok(Some(None)) => {
                if !cfg.wal_receiver_timeout.is_zero() && last_recv.elapsed() >= cfg.wal_receiver_timeout {
                    return Err(PgError::io(
                        "terminating walreceiver due to timeout",
                        &io::Error::new(io::ErrorKind::TimedOut, "wal_receiver_timeout exceeded"),
                    ));
                }
                if !cfg.wal_receiver_status_interval.is_zero()
                    && last_status.elapsed() >= cfg.wal_receiver_status_interval
                {
                    send_periodic_status_ack(&mut stream, shared, standby_id)?;
                    last_status = std::time::Instant::now();
                }
                continue;
            }
            Ok(None) => {
                return Err(PgError::io(
                    "primary closed replication stream",
                    &io::Error::from(io::ErrorKind::UnexpectedEof),
                ));
            }
            Err(e) => return Err(e),
        };
        match frame {
            ReplFrame::Error { sqlstate, message } => {
                let code = SqlState::from_code(&sqlstate).unwrap_or(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                return Err(PgError::new(code, message));
            }
            ReplFrame::PageData { page_id, raw } => {
                if page_id == 0 {
                    return Err(protocol_err("page id 0 is invalid"));
                }
                if raw.len() != welcome.page_size as usize {
                    return Err(protocol_err(format!(
                        "page {page_id} length {} does not match page size {}",
                        raw.len(),
                        welcome.page_size
                    )));
                }
                let _ = decode_page(welcome.page_size, PageId(page_id), &raw)?;
                if !state.is_full && page_id <= state.cur_page_count {
                    return Err(diverged_err(format!(
                        "incremental stream attempted to overwrite existing page {page_id} (applied page_count {})",
                        state.cur_page_count
                    )));
                }
                let next_bytes = pending_bytes
                    .checked_add(raw.len())
                    .ok_or_else(|| protocol_err("pending replication batch size overflow"))?;
                if pending_pages.len() >= MAX_PENDING_BATCH_PAGES || next_bytes > MAX_PENDING_BATCH_BYTES {
                    return Err(protocol_err("pending replication batch exceeded memory limit"));
                }
                pending_bytes = next_bytes;
                pending_pages.push((page_id, raw));
            }
            ReplFrame::CommitBatch(batch) => {
                validate_commit_batch(&batch, &welcome, pending_pages.len(), &state)?;
                pending_bytes = 0;
                if !sleep_with_keepalive(
                    &shared.stop,
                    cfg.recovery_min_apply_delay,
                    cfg.wal_receiver_status_interval,
                    &mut stream,
                    shared,
                    standby_id,
                )? {
                    let _ = send_repl_frame(&mut stream, &ReplFrame::Bye);
                    let _ = stream.flush();
                    return Ok(());
                }

                // Apply atomically (serialized with reclaim so slots never race a punch pass).
                let _reclaim_guard = shared.reclaimer.lock().unwrap_or_else(|e| e.into_inner());
                let next_slot = apply_commit_batch_pages(
                    &shared.data_path,
                    &welcome,
                    &batch,
                    &mut pending_pages,
                    &mut state,
                )?;

                state.cur_slot = next_slot;
                state.cur_seq = batch.commit_seq;
                state.cur_page_count = batch.page_count;
                drop(_reclaim_guard);

                append_history_file(&shared.data_path, &batch.history_entries)?;
                write_sidecar(
                    &shared.data_path,
                    &StandbySidecar {
                        standby_id,
                        db_uuid: welcome.db_uuid,
                        writer_id: batch.writer_id,
                        writer_epoch: batch.writer_epoch,
                        page_generation: batch.page_generation,
                        commit_seq: batch.commit_seq,
                        page_count: batch.page_count,
                    },
                )?;
                StandbyNode::open_or_refresh_read_server(shared, cfg)?;
                {
                    let mut hist = shared.history.lock().unwrap_or_else(|e| e.into_inner());
                    hist.extend(batch.history_entries);
                    if hist.len() > MAX_STANDBY_HISTORY_IN_MEM {
                        let drop_n = hist.len() - MAX_STANDBY_HISTORY_IN_MEM;
                        hist.drain(0..drop_n);
                    }
                    let mut st = shared.status.lock().unwrap_or_else(|e| e.into_inner());
                    st.writer_id = batch.writer_id;
                    st.writer_epoch = batch.writer_epoch;
                    st.page_generation = batch.page_generation;
                    st.applied_commit_seq = batch.commit_seq;
                    st.applied_page_count = batch.page_count;
                    st.history_entries = hist.len();
                    st.batches_applied += 1;
                }
                {
                    let mut ready = shared.ready.lock().unwrap_or_else(|e| e.into_inner());
                    if !*ready {
                        *ready = true;
                        shared.ready_cv.notify_all();
                    }
                }

                if let Some(hook) = &cfg.before_ack {
                    hook(batch.commit_seq);
                }
                send_repl_frame(
                    &mut stream,
                    &ReplFrame::Ack(AckMsg {
                        commit_seq: batch.commit_seq,
                        flushed_page_count: batch.page_count,
                        writer_epoch: batch.writer_epoch,
                        standby_id,
                    }),
                )?;
                stream.flush().map_err(|e| PgError::io("standby ack flush", &e))?;
                last_status = std::time::Instant::now();
            }
            ReplFrame::Ping => {}
            ReplFrame::Bye => return Ok(()),
            ReplFrame::Auth { .. } | ReplFrame::Hello(_) | ReplFrame::Ack(_) | ReplFrame::Welcome(_) => {
                return Err(protocol_err("unexpected client frame received from primary"));
            }
        }
        if !cfg.wal_receiver_status_interval.is_zero()
            && last_status.elapsed() >= cfg.wal_receiver_status_interval
        {
            send_periodic_status_ack(&mut stream, shared, standby_id)?;
            last_status = std::time::Instant::now();
        }
    }
    let _ = send_repl_frame(&mut stream, &ReplFrame::Bye);
    let _ = stream.flush();
    Ok(())
}

fn send_periodic_status_ack(
    stream: &mut TcpStream,
    shared: &Arc<StandbyShared>,
    standby_id: [u8; 16],
) -> Result<()> {
    let (writer_epoch, commit_seq, page_count) = {
        let st = shared.status.lock().unwrap_or_else(|e| e.into_inner());
        (st.writer_epoch, st.applied_commit_seq, st.applied_page_count)
    };
    send_repl_frame(
        stream,
        &ReplFrame::Ack(AckMsg {
            commit_seq,
            flushed_page_count: page_count,
            writer_epoch,
            standby_id,
        }),
    )?;
    stream.flush().map_err(|e| PgError::io("standby status ack flush", &e))
}

#[cfg(test)]
#[path = "standby_follower_tests.rs"]
mod tests;
