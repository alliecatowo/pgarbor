//! Primary-side replication streaming server, `SyncAckHub`, and `ReplicatedServer`.
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pgarbor::Database;
use pgarbor_common::{PageId, PgError, Result, SqlState};
use pgarbor_storage::container::recovery::read_slots;
use pgarbor_storage::format::consts::FEATURE_ENCRYPTED_PAGES;
use pgarbor_wire::{Server, ServerConfig};

use crate::meta::{
    diverged_err, init_primary_identity, read_history_entries_after, read_identity,
    read_identity_from_kv, synthesize_history_entry, validate_follower_lineage,
};
use crate::protocol::{
    protocol_err, recv_repl_frame, recv_repl_frame_poll, send_repl_frame, CommitBatchMsg,
    ReplFrame, WelcomeMsg, MODE_FULL, MODE_INCREMENTAL,
};
use crate::reclaim::trace_reachable_from_roots;
use crate::{
    ReplicationIdentity, ReplicationServerConfig, SyncAckResult, SyncReplMode, SyncStandbyNames,
    REPL_MAGIC, REPL_PROTOCOL_VERSION,
};

#[derive(Debug, Default)]
struct SyncAckState {
    latest_commit_seq: u64,
    standby_flushed: HashMap<[u8; 16], u64>,
    standby_names: HashMap<[u8; 16], String>,
    stop: bool,
}

/// Coordinates commit wakeups and synchronous standby flush acknowledgments using its own
/// `Mutex` + `Condvar`, completely independent of the container's writer mutex.
#[derive(Debug, Default)]
pub struct SyncAckHub {
    state: Mutex<SyncAckState>,
    cv: Condvar,
}

impl SyncAckHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Notify replication senders that the primary committed `commit_seq` (writer lock already released).
    pub fn notify_primary_commit(&self, commit_seq: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if commit_seq > st.latest_commit_seq {
            st.latest_commit_seq = commit_seq;
        }
        self.cv.notify_all();
    }

    /// Wait briefly for `latest_commit_seq > after_seq` or shutdown.
    pub(crate) fn wait_for_commit_advance(&self, after_seq: u64, timeout: Duration) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stop || guard.latest_commit_seq > after_seq {
            return !guard.stop;
        }
        let (guard, _) = self.cv.wait_timeout(guard, timeout).unwrap_or_else(|e| e.into_inner());
        !guard.stop
    }

    /// Record a durable flush ack from a connected standby matching `expected_epoch`.
    pub fn record_ack(&self, standby_id: [u8; 16], writer_epoch: u64, expected_epoch: u64, flushed_seq: u64) {
        if writer_epoch != expected_epoch {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = st.standby_flushed.entry(standby_id).or_insert(0);
        if flushed_seq > *entry {
            *entry = flushed_seq;
            self.cv.notify_all();
        }
    }

    /// Wait until `min_standbys` standbys have durably flushed `commit_seq`.
    /// Never acquires the primary's writer mutex so concurrent writers make progress.
    pub fn wait_for_sync_ack(&self, commit_seq: u64, mode: &SyncReplMode) -> Result<SyncAckResult> {
        let (min_standbys, timeout) = match mode {
            SyncReplMode::Async => {
                return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
            }
            SyncReplMode::Sync { min_standbys, timeout } => (*min_standbys, *timeout),
        };
        if min_standbys == 0 {
            return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
        }
        let start = Instant::now();
        let deadline = start + timeout;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let acked = guard.standby_flushed.values().filter(|&&s| s >= commit_seq).count();
            if acked >= min_standbys {
                return Ok(SyncAckResult {
                    commit_seq,
                    acked_standbys: acked,
                    waited: start.elapsed(),
                });
            }
            if guard.stop {
                return Err(PgError::new(
                    SqlState::ADMIN_SHUTDOWN,
                    format!("server shutting down while waiting for synchronous standby acknowledgment of commit {commit_seq}"),
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PgError::new(
                    SqlState::QUERY_CANCELED,
                    format!(
                        "timed out waiting for synchronous standby acknowledgment of commit {commit_seq} (acked {acked}/{min_standbys})"
                    ),
                ));
            }
            let (next, _) = self
                .cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// Record the `application_name` associated with a connected standby id.
    pub fn register_standby_name(&self, standby_id: [u8; 16], application_name: impl Into<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.standby_names.insert(standby_id, application_name.into());
        self.cv.notify_all();
    }

    /// Remove a disconnected standby from both flush tracking and name registration.
    pub fn unregister_standby(&self, standby_id: [u8; 16]) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let r1 = st.standby_flushed.remove(&standby_id).is_some();
        let r2 = st.standby_names.remove(&standby_id).is_some();
        if r1 || r2 { self.cv.notify_all(); }
    }

    /// Wait until `sync_names` (PG 18.7 `synchronous_standby_names`) is satisfied for `commit_seq`.
    /// Never acquires the primary's writer mutex.
    pub fn wait_for_sync_standby_ack(
        &self,
        commit_seq: u64,
        sync_names: &SyncStandbyNames,
        timeout: Duration,
    ) -> Result<SyncAckResult> {
        if !sync_names.is_enabled() {
            return Ok(SyncAckResult { commit_seq, acked_standbys: 0, waited: Duration::ZERO });
        }
        let start = Instant::now();
        let deadline = start.checked_add(timeout);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let standbys: Vec<(&str, u64)> = guard
                .standby_flushed
                .iter()
                .map(|(id, &seq)| (guard.standby_names.get(id).map_or("", String::as_str), seq))
                .collect();
            let acked = sync_names.acked_standbys_for_commit(commit_seq, &standbys);
            if sync_names.is_commit_satisfied(commit_seq, &standbys) {
                return Ok(SyncAckResult { commit_seq, acked_standbys: acked, waited: start.elapsed() });
            }
            if guard.stop {
                return Err(PgError::new(
                    SqlState::ADMIN_SHUTDOWN,
                    format!("server shutting down while waiting for synchronous standby acknowledgment of commit {commit_seq}"),
                ));
            }
            let now = Instant::now();
            if deadline.is_some_and(|d| now >= d) {
                return Err(PgError::new(
                    SqlState::QUERY_CANCELED,
                    format!(
                        "timed out waiting for synchronous standby acknowledgment of commit {commit_seq} (acked {acked}/{})",
                        sync_names.required_standbys()
                    ),
                ));
            }
            let remaining = deadline.map_or(Duration::from_secs(3600), |d| d.saturating_duration_since(now));
            let (next, _) = self.cv.wait_timeout(guard, remaining).unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    pub fn standby_positions(&self) -> Vec<([u8; 16], u64)> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = st.standby_flushed.iter().map(|(&k, &v)| (k, v)).collect();
        out.sort_unstable();
        out
    }

    pub fn request_stop(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stop = true;
        self.cv.notify_all();
    }

    pub fn is_stopping(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stop
    }
}

/// Primary-side TCP streaming server shipping reachable new pages and history entries.
pub struct ReplicationServer {
    db: Database,
    cfg: ReplicationServerConfig,
    addr: SocketAddr,
    identity: ReplicationIdentity,
    hub: Arc<SyncAckHub>,
    stop: Arc<AtomicBool>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn ensure_primary_unencrypted(db: &Database) -> Result<()> {
    let c = db.engine().container();
    if c.vfs().is_encrypted()
        || (c.superblock().feature_flags & FEATURE_ENCRYPTED_PAGES) != 0
    {
        return Err(PgError::unimplemented(
            "REPL-ENC",
            "streaming replication is unsupported on encrypted databases",
        ));
    }
    let snap = c.snapshot();
    if let Ok(slots) = read_slots(snap.pager().file(), c.path())
        && slots.iter().any(|s| s.valid().is_some_and(|sb| (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0))
    {
        return Err(PgError::unimplemented(
            "REPL-ENC",
            "streaming replication is unsupported on encrypted databases",
        ));
    }
    Ok(())
}

impl ReplicationServer {
    pub fn start(db: Database, cfg: ReplicationServerConfig) -> Result<Self> {
        ensure_primary_unencrypted(&db)?;
        cfg.validate()?;
        let bind_host = if cfg.host.eq_ignore_ascii_case("localhost") {
            "127.0.0.1"
        } else {
            cfg.host.trim_start_matches('[').trim_end_matches(']')
        };
        if !is_loopback_host(bind_host) && cfg.auth_token.is_none() && !cfg.allow_nonloopback {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!(
                    "refusing to bind unauthenticated replication listener on non-loopback host \"{bind_host}\""
                ),
            )
            .with_hint("Set ReplicationServerConfig::auth_token or explicitly opt in with allow_nonloopback."));
        }
        let identity = init_primary_identity(&db)?;
        let listener = TcpListener::bind((bind_host, cfg.port)).map_err(|e| {
            let msg = if e.kind() == io::ErrorKind::AddrInUse {
                format!("could not bind replication listener {}:{}: address in use", cfg.host, cfg.port)
            } else {
                format!("could not bind replication listener {}:{}: {e}", cfg.host, cfg.port)
            };
            PgError::new(SqlState::IO_ERROR, msg)
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|e| PgError::io("replication listener nonblocking", &e))?;
        let addr = listener.local_addr().map_err(|e| PgError::io("replication local_addr", &e))?;
        let hub = SyncAckHub::new();
        hub.notify_primary_commit(identity.commit_seq);
        let stop = Arc::new(AtomicBool::new(false));
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let t_db = db.clone();
        let t_cfg = cfg.clone();
        let t_hub = Arc::clone(&hub);
        let t_stop = Arc::clone(&stop);
        let t_workers = Arc::clone(&workers);
        let initial_epoch = identity.writer_epoch;
        let accept_thread = std::thread::Builder::new()
            .name("pgarbor-repl-accept".to_string())
            .spawn(move || {
                while !t_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            if stream.set_nonblocking(false).is_err() || stream.set_nodelay(true).is_err() {
                                continue;
                            }
                            {
                                let mut workers = t_workers.lock().unwrap_or_else(|e| e.into_inner());
                                workers.retain(|h| !h.is_finished());
                                if workers.len() >= t_cfg.max_standbys {
                                    continue;
                                }
                            }
                            let w_db = t_db.clone();
                            let w_cfg = t_cfg.clone();
                            let w_hub = Arc::clone(&t_hub);
                            let w_stop = Arc::clone(&t_stop);
                            if let Ok(h) = std::thread::Builder::new()
                                .name("pgarbor-repl-sender".to_string())
                                .spawn(move || {
                                    if let Err(err) = serve_standby_stream(
                                        w_db,
                                        w_cfg,
                                        w_hub,
                                        w_stop,
                                        stream,
                                        initial_epoch,
                                    ) {
                                        eprintln!("pgarbor-repl: stream ended: {}", err.message);
                                    }
                                })
                            {
                                t_workers.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn replication accept thread: {e}")))?;

        Ok(Self {
            db,
            cfg,
            addr,
            identity,
            hub,
            stop,
            accept_thread: Mutex::new(Some(accept_thread)),
            workers,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        let host = if self.addr.ip().is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            self.addr.ip().to_string()
        };
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        format!("pgarbor-repl://{host}:{}", self.addr.port())
    }

    pub fn identity(&self) -> &ReplicationIdentity {
        &self.identity
    }

    pub fn hub(&self) -> Arc<SyncAckHub> {
        Arc::clone(&self.hub)
    }

    /// Signal replication senders that a new commit is durable (call AFTER releasing the writer mutex).
    pub fn notify_commit(&self, commit_seq: u64) {
        self.hub.notify_primary_commit(commit_seq);
    }

    /// Wait for synchronous standby flush acknowledgment according to `cfg.sync_mode`.
    /// Never acquires the primary's writer mutex.
    pub fn wait_for_sync_ack(&self, commit_seq: u64) -> Result<SyncAckResult> {
        self.hub.wait_for_sync_ack(commit_seq, &self.cfg.sync_mode)
    }

    pub fn latest_commit_seq(&self) -> u64 {
        self.db.engine().container().commit_seq().0
    }

    /// Configured `synchronous_standby_names` specification.
    pub fn synchronous_standby_names(&self) -> &SyncStandbyNames {
        &self.cfg.synchronous_standby_names
    }

    /// Configured `synchronized_standby_slots` list.
    pub fn synchronized_standby_slots(&self) -> &[String] {
        &self.cfg.synchronized_standby_slots
    }

    /// Configured `archive_timeout` (`Duration::ZERO` disables).
    pub fn archive_timeout(&self) -> Duration {
        self.cfg.archive_timeout
    }

    pub fn shutdown(&self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        self.hub.request_stop();
        if let Some(h) = self.accept_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
        let handles = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
        for h in handles {
            let _ = h.join();
        }
        Ok(())
    }
}

impl Drop for ReplicationServer {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Convenience wrapper running a PostgreSQL v3 `Server` alongside a `ReplicationServer` with
/// post-commit notifications wired through `ServerConfig::on_commit` (zero crate cycle).
pub struct ReplicatedServer {
    sql: Server,
    repl: ReplicationServer,
}

impl ReplicatedServer {
    pub fn start(db: Database, mut cfg: ServerConfig, repl_cfg: ReplicationServerConfig) -> Result<Self> {
        let sync_mode = repl_cfg.sync_mode.clone();
        let repl = ReplicationServer::start(db.clone(), repl_cfg)?;
        let hub = repl.hub();
        let prev = cfg.on_commit.take();
        cfg.on_commit = Some(Arc::new(move |seq| {
            hub.notify_primary_commit(seq);
            if matches!(sync_mode, SyncReplMode::Sync { .. })
                && let Err(err) = hub.wait_for_sync_ack(seq, &sync_mode)
            {
                eprintln!("pgarbor-repl: synchronous ack failed for commit {seq}: {}", err.message);
            }
            if let Some(cb) = &prev {
                cb(seq);
            }
        }));
        match Server::start(db, cfg) {
            Ok(sql) => Ok(Self { sql, repl }),
            Err(err) => {
                let _ = repl.shutdown();
                Err(err)
            }
        }
    }

    pub fn sql(&self) -> &Server {
        &self.sql
    }

    pub fn replication(&self) -> &ReplicationServer {
        &self.repl
    }

    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.sql.tcp_addr()
    }

    pub fn replication_addr(&self) -> SocketAddr {
        self.repl.local_addr()
    }

    pub fn replication_url(&self) -> String {
        self.repl.url()
    }

    pub fn replication_hub(&self) -> Arc<SyncAckHub> {
        self.repl.hub()
    }

    pub fn notify_commit(&self, commit_seq: u64) {
        self.repl.notify_commit(commit_seq);
    }

    pub fn wait_for_sync_ack(&self, commit_seq: u64) -> Result<SyncAckResult> {
        self.repl.wait_for_sync_ack(commit_seq)
    }

    pub fn shutdown(&self) -> Result<()> {
        let sql_res = self.sql.shutdown();
        let repl_res = self.repl.shutdown();
        sql_res?;
        repl_res
    }
}

fn send_error_and_flush(stream: &mut TcpStream, err: &PgError) {
    let _ = send_repl_frame(
        stream,
        &ReplFrame::Error { sqlstate: err.sqlstate.code().to_string(), message: err.message.clone() },
    );
    let _ = stream.flush();
}

fn serve_standby_stream(
    db: Database,
    cfg: ReplicationServerConfig,
    hub: Arc<SyncAckHub>,
    stop: Arc<AtomicBool>,
    mut stream: TcpStream,
    expected_epoch: u64,
) -> Result<()> {
    let _ = stream.set_read_timeout(Some(cfg.io_timeout));
    let _ = stream.set_write_timeout(Some(cfg.io_timeout));

    let mut magic = [0u8; 8];
    stream.read_exact(&mut magic).map_err(|e| PgError::io("replication greeting read", &e))?;
    if magic != REPL_MAGIC {
        let err = protocol_err("invalid replication greeting magic");
        send_error_and_flush(&mut stream, &err);
        return Err(err);
    }
    stream.write_all(&REPL_MAGIC).map_err(|e| PgError::io("replication greeting write", &e))?;
    stream.flush().map_err(|e| PgError::io("replication greeting flush", &e))?;

    let first_frame = recv_repl_frame(&mut stream)?;
    let hello = if let Some(expected_token) = cfg.auth_token.as_deref() {
        match first_frame {
            Some(ReplFrame::Auth { token }) if ct_eq_bytes(&token, expected_token.as_bytes()) => {}
            Some(_) => {
                let err = PgError::new(
                    SqlState::INVALID_PASSWORD,
                    "replication authentication failed",
                );
                send_error_and_flush(&mut stream, &err);
                return Err(err);
            }
            None => return Ok(()),
        }
        match recv_repl_frame(&mut stream)? {
            Some(ReplFrame::Hello(h)) => h,
            Some(_) => {
                let err = protocol_err("expected Hello frame");
                send_error_and_flush(&mut stream, &err);
                return Err(err);
            }
            None => return Ok(()),
        }
    } else {
        match first_frame {
            Some(ReplFrame::Hello(h)) => h,
            Some(ReplFrame::Auth { .. }) => {
                let err = protocol_err("unexpected Auth frame when server requires no token");
                send_error_and_flush(&mut stream, &err);
                return Err(err);
            }
            Some(_) => {
                let err = protocol_err("expected Hello frame");
                send_error_and_flush(&mut stream, &err);
                return Err(err);
            }
            None => return Ok(()),
        }
    };
    if hello.protocol_version != REPL_PROTOCOL_VERSION {
        let err = PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("unsupported replication protocol version {}", hello.protocol_version),
        );
        send_error_and_flush(&mut stream, &err);
        return Err(err);
    }

    let primary_id = read_identity(&db)?;
    let mode = if !hello.has_state {
        MODE_FULL
    } else {
        match validate_follower_lineage(&primary_id, &hello) {
            Ok(()) => MODE_INCREMENTAL,
            Err(_err) if hello.allow_full_copy && cfg.allow_full_copy_fallback => MODE_FULL,
            Err(err) => {
                send_error_and_flush(&mut stream, &err);
                return Err(err);
            }
        }
    };

    let page_size = db.engine().container().page_size();
    send_repl_frame(
        &mut stream,
        &ReplFrame::Welcome(WelcomeMsg {
            protocol_version: REPL_PROTOCOL_VERSION,
            page_size,
            db_uuid: primary_id.db_uuid,
            writer_id: primary_id.writer_id,
            writer_epoch: primary_id.writer_epoch,
            page_generation: primary_id.page_generation,
            commit_seq: primary_id.commit_seq,
            page_count: primary_id.page_count,
            mode,
            writer_history: primary_id.writer_history.clone(),
        }),
    )?;
    stream.flush().map_err(|e| PgError::io("replication welcome flush", &e))?;

    // Dedicated reader thread processes Ack/Bye frames immediately while sender streams/waits.
    let mut ack_stream = stream.try_clone().map_err(|e| PgError::io("replication clone stream", &e))?;
    let _ = ack_stream.set_read_timeout(Some(Duration::from_millis(100)));
    let r_hub = Arc::clone(&hub);
    let r_stop = Arc::clone(&stop);
    let conn_closed = Arc::new(AtomicBool::new(false));
    let r_closed = Arc::clone(&conn_closed);
    let bound_standby_id = hello.standby_id;
    let reader_handle = std::thread::Builder::new()
        .name("pgarbor-repl-ack-reader".to_string())
        .spawn(move || {
            while !r_stop.load(Ordering::Acquire) && !r_closed.load(Ordering::Acquire) {
                match recv_repl_frame_poll(&mut ack_stream) {
                    Ok(Some(Some(ReplFrame::Ack(ack)))) => {
                        if ack.standby_id == bound_standby_id {
                            r_hub.record_ack(
                                bound_standby_id,
                                ack.writer_epoch,
                                expected_epoch,
                                ack.commit_seq,
                            );
                        }
                    }
                    Ok(Some(Some(ReplFrame::Ping))) | Ok(Some(None)) => {}
                    Ok(Some(Some(ReplFrame::Bye))) | Ok(None) => {
                        r_closed.store(true, Ordering::Release);
                        break;
                    }
                    Ok(Some(Some(_))) => {}
                    Err(_) => {
                        r_closed.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        })
        .ok();

    let (mut last_seq, mut last_page_count, mut force_full) = if mode == MODE_FULL {
        (0u64, 0u64, true)
    } else {
        (hello.commit_seq, hello.page_count, false)
    };
    let mut last_page_gen = primary_id.page_generation;
    let mut last_epoch = primary_id.writer_epoch;

    let result = (|| -> Result<()> {
        while !stop.load(Ordering::Acquire) && !conn_closed.load(Ordering::Acquire) {
            let container = db.engine().container();
            let snap = loop {
                if container.has_pending_durable() {
                    container.flush_durable()?;
                }
                let s = container.snapshot();
                if s.pager().deferred_page_count() == 0 {
                    break s;
                }
                container.flush_durable()?;
            };
            let sb = *snap.superblock();
            if (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
                let err = PgError::unimplemented(
                    "REPL-ENC",
                    "streaming replication is unsupported on encrypted databases",
                );
                send_error_and_flush(&mut stream, &err);
                return Err(err);
            }
            let cur_seq = sb.commit_seq.0;
            if force_full || cur_seq > last_seq {
                let cur_dir = snap.directory();
                let id = read_identity_from_kv(&cur_dir, sb.db_uuid.0, cur_seq, sb.page_count)?;
                if !force_full && (id.page_generation != last_page_gen || id.writer_epoch != last_epoch) {
                    let err = diverged_err(format!(
                        "replication source diverged mid-stream: epoch {}->{}, page_gen {}->{}",
                        last_epoch, id.writer_epoch, last_page_gen, id.page_generation
                    ));
                    send_error_and_flush(&mut stream, &err);
                    return Err(err);
                }
                if !force_full && sb.page_count < last_page_count {
                    let err = diverged_err(format!(
                        "replication source diverged mid-stream: page_count decreased {} -> {}",
                        last_page_count, sb.page_count
                    ));
                    send_error_and_flush(&mut stream, &err);
                    return Err(err);
                }

                let pager = snap.pager();
                let read_raw = |pid: u64| pager.read_raw(PageId(pid));
                let reachable = trace_reachable_from_roots(
                    sb.page_size,
                    sb.page_count,
                    &[sb.directory_root.0],
                    &read_raw,
                )?;
                let min_page = if force_full { 1 } else { last_page_count.saturating_add(1) };
                let mut to_send: Vec<u64> = reachable.into_iter().filter(|&pid| pid >= min_page).collect();
                to_send.sort_unstable();

                for pid in &to_send {
                    let raw = pager.read_raw(PageId(*pid))?;
                    send_repl_frame(&mut stream, &ReplFrame::PageData { page_id: *pid, raw })?;
                }
                let mut history_entries = read_history_entries_after(&cur_dir, last_seq, cur_seq)?;
                if !history_entries.iter().any(|h| h.commit_seq == cur_seq) {
                    history_entries.push(synthesize_history_entry(&cur_dir, cur_seq, sb.directory_root.0));
                }
                let sb_image = sb.encode()?;
                send_repl_frame(
                    &mut stream,
                    &ReplFrame::CommitBatch(CommitBatchMsg {
                        commit_seq: cur_seq,
                        page_count: sb.page_count,
                        directory_root: sb.directory_root.0,
                        superblock_image: sb_image,
                        writer_id: id.writer_id,
                        writer_epoch: id.writer_epoch,
                        page_generation: id.page_generation,
                        pages_sent: to_send.len() as u64,
                        history_entries,
                    }),
                )?;
                stream.flush().map_err(|e| PgError::io("replication batch flush", &e))?;
                last_seq = cur_seq;
                last_page_count = sb.page_count;
                last_page_gen = id.page_generation;
                last_epoch = id.writer_epoch;
                force_full = false;
                continue;
            }
            hub.wait_for_commit_advance(last_seq, cfg.poll_interval);
        }
        Ok(())
    })();

    conn_closed.store(true, Ordering::Release);
    if let Some(rh) = reader_handle {
        let _ = rh.join();
    }
    hub.unregister_standby(bound_standby_id);
    result
}
