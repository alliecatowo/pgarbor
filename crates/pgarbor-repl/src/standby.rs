//! Standby follower (`StandbyNode`), read-only query listener (`StandbyReadServer`), durable
//! sidecar state/history (using `crc32c`), and clean promotion (`promote_file`/`promote_database`).
use std::fs::{File, OpenOptions as FsOpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crc32c::crc32c;
use pgarbor::{Database, OpenOptions, VerifyLevel};
use pgarbor_common::{KvWrite, PageId, PgError, Result, SqlState};
use pgarbor_storage::format::consts::{FEATURE_ENCRYPTED_PAGES, FEATURE_HISTORY_RECLAIM};
use pgarbor_storage::format::{
    decode_page, file_len_for, is_valid_page_size, page_offset, SUPERBLOCK_SLOT_SIZE,
};
use pgarbor_storage::io::{parent_dir, sibling_path, OpenMode, OsVfs, Vfs};
use pgarbor_wire::shared::Shared;
use pgarbor_wire::{ListenAddr, ServerConfig};

use crate::meta::{
    decode_history_entry, diverged_err, encode_history_entry, encode_writer_history,
    import_canonical_history, random_id16, read_identity, read_identity_from_kv,
};
use crate::protocol::{
    protocol_err, read_arr, read_bytes, read_u32_le, read_u64_le, recv_repl_frame,
    recv_repl_frame_poll, send_repl_frame, AckMsg, HelloMsg, ReplFrame, MODE_FULL,
};
use crate::reclaim::{decode_superblock_slot, read_active_slot_from_file, StandbyReclaimer};
use crate::{
    parse_primary_url, HistoryEntry, PromoteReport, ReclaimReport, StandbyConfig, StandbyStatus,
    WriterHistoryEntry, MAX_REPL_FRAME_LEN, META_PAGE_GENERATION, META_PROMOTED_FROM,
    META_STANDBY_MODE, META_WRITER_EPOCH, META_WRITER_HISTORY, META_WRITER_ID, REPL_MAGIC,
    REPL_PROTOCOL_VERSION,
};

const STANDBY_LOCK_SUFFIX: &str = ".standby.lock";
const STANDBY_STATE_SUFFIX: &str = ".standby-state";
const STANDBY_HISTORY_SUFFIX: &str = ".standby-history";
const REPL_TEMP_SUFFIX: &str = ".repl-tmp";
const STATE_MAGIC: [u8; 8] = *b"PGASTB\x01\0";
const HISTORY_FILE_MAGIC: [u8; 8] = *b"PGAHST\x01\0";
const MAX_PENDING_BATCH_PAGES: usize = 65_536;
const MAX_PENDING_BATCH_BYTES: usize = 256 * 1024 * 1024;
const MAX_STANDBY_HISTORY_IN_MEM: usize = 10_000;

fn acquire_standby_lock(data_path: &Path) -> Result<File> {
    let lock_path = sibling_path(data_path, STANDBY_LOCK_SUFFIX);
    let file = FsOpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| PgError::io(&format!("could not open standby lock \"{}\"", lock_path.display()), &e))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(PgError::new(
            SqlState::OBJECT_IN_USE,
            format!("standby data file \"{}\" is already managed by a running standby process", data_path.display()),
        )),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(PgError::io(&format!("could not lock standby \"{}\"", lock_path.display()), &e))
        }
    }
}

#[derive(Clone, Debug)]
struct StandbySidecar {
    standby_id: [u8; 16],
    db_uuid: [u8; 16],
    writer_id: [u8; 16],
    writer_epoch: u64,
    page_generation: u64,
    commit_seq: u64,
    page_count: u64,
}

fn write_sidecar(data_path: &Path, sc: &StandbySidecar) -> Result<()> {
    let path = sibling_path(data_path, STANDBY_STATE_SUFFIX);
    let tmp = sibling_path(data_path, ".standby-state.tmp");
    let mut buf = Vec::with_capacity(92);
    buf.extend_from_slice(&STATE_MAGIC);
    buf.extend_from_slice(&sc.standby_id);
    buf.extend_from_slice(&sc.db_uuid);
    buf.extend_from_slice(&sc.writer_id);
    buf.extend_from_slice(&sc.writer_epoch.to_le_bytes());
    buf.extend_from_slice(&sc.page_generation.to_le_bytes());
    buf.extend_from_slice(&sc.commit_seq.to_le_bytes());
    buf.extend_from_slice(&sc.page_count.to_le_bytes());
    let csum = crc32c(&buf);
    buf.extend_from_slice(&csum.to_le_bytes());
    let f = OsVfs
        .open(&tmp, OpenMode::CreateTruncate)
        .map_err(|e| PgError::io("standby state write", &e))?;
    f.write_all_at(0, &buf).map_err(|e| PgError::io("standby state write", &e))?;
    f.sync_data().map_err(|e| PgError::io("standby state sync", &e))?;
    drop(f);
    OsVfs.rename(&tmp, &path).map_err(|e| PgError::io("standby state rename", &e))?;
    OsVfs.sync_dir(&parent_dir(&path)).map_err(|e| PgError::io("standby state dir sync", &e))?;
    Ok(())
}

fn read_sidecar(data_path: &Path) -> Result<Option<StandbySidecar>> {
    let path = sibling_path(data_path, STANDBY_STATE_SUFFIX);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PgError::io("standby state read", &e)),
    };
    if bytes.len() != 92 || bytes[..8] != STATE_MAGIC {
        return Err(PgError::corruption("standby state file is corrupt"));
    }
    let stored_crc = u32::from_le_bytes([bytes[88], bytes[89], bytes[90], bytes[91]]);
    if crc32c(&bytes[..88]) != stored_crc {
        return Err(PgError::corruption("standby state file checksum mismatch"));
    }
    let mut pos = 8;
    Ok(Some(StandbySidecar {
        standby_id: read_arr::<16>(&bytes, &mut pos)?,
        db_uuid: read_arr::<16>(&bytes, &mut pos)?,
        writer_id: read_arr::<16>(&bytes, &mut pos)?,
        writer_epoch: read_u64_le(&bytes, &mut pos)?,
        page_generation: read_u64_le(&bytes, &mut pos)?,
        commit_seq: read_u64_le(&bytes, &mut pos)?,
        page_count: read_u64_le(&bytes, &mut pos)?,
    }))
}

fn append_history_file(data_path: &Path, entries: &[HistoryEntry]) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let path = sibling_path(data_path, STANDBY_HISTORY_SUFFIX);
    let mut file = FsOpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| PgError::io("standby history open", &e))?;
    let need_magic = file.metadata().map(|m| m.len()).unwrap_or(0) == 0;
    if need_magic {
        file.write_all(&HISTORY_FILE_MAGIC).map_err(|e| PgError::io("standby history write", &e))?;
    }
    for e in entries {
        let enc = encode_history_entry(e);
        let csum = crc32c(&enc);
        file.write_all(&(enc.len() as u32).to_le_bytes())
            .map_err(|err| PgError::io("standby history write", &err))?;
        file.write_all(&enc).map_err(|err| PgError::io("standby history write", &err))?;
        file.write_all(&csum.to_le_bytes())
            .map_err(|err| PgError::io("standby history write", &err))?;
    }
    file.sync_data().map_err(|e| PgError::io("standby history sync", &e))?;
    Ok(())
}

fn read_history_file(data_path: &Path) -> Result<Vec<HistoryEntry>> {
    let path = sibling_path(data_path, STANDBY_HISTORY_SUFFIX);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(PgError::io("standby history read", &e)),
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() < 8 || bytes[..8] != HISTORY_FILE_MAGIC {
        return Err(PgError::corruption("standby history file has bad magic"));
    }
    let mut pos = 8;
    let mut out = Vec::new();
    while pos < bytes.len() {
        if bytes.len() - pos < 8 {
            break; // Ignore incomplete trailing record after hard kill.
        }
        let len = read_u32_le(&bytes, &mut pos)? as usize;
        if len > MAX_REPL_FRAME_LEN || bytes.len() - pos < len + 4 {
            break;
        }
        let enc = read_bytes(&bytes, &mut pos, len)?;
        let stored = read_u32_le(&bytes, &mut pos)?;
        if crc32c(enc) != stored {
            return Err(PgError::corruption("standby history record checksum mismatch"));
        }
        out.push(decode_history_entry(enc)?);
    }
    Ok(out)
}

// ---- Standby read-only PostgreSQL v3 listener (swaps read-only Database per batch) ----

struct StandbyReadServer {
    addr: SocketAddr,
    current: Arc<RwLock<Arc<Shared>>>,
    /// Tracks all previously swapped `Shared` instances so active pre-swap readers remain pinned
    /// against reclaim hole-punching and are cleanly terminated on shutdown.
    live: Mutex<Vec<Weak<Shared>>>,
    stop: Arc<AtomicBool>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl StandbyReadServer {
    fn start(db: Database, cfg: ServerConfig) -> Result<Self> {
        cfg.validate()?;
        let bind_addr = match cfg.listen.first() {
            Some(ListenAddr::Tcp { host, port }) => {
                let h = if host.eq_ignore_ascii_case("localhost") {
                    "127.0.0.1"
                } else {
                    host.trim_start_matches('[').trim_end_matches(']')
                };
                (h.to_string(), *port)
            }
            _ => return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "standby requires a TCP listener")),
        };
        let listener = TcpListener::bind((bind_addr.0.as_str(), bind_addr.1)).map_err(|e| {
            let msg = if e.kind() == io::ErrorKind::AddrInUse {
                format!("could not bind {}:{}: address in use", bind_addr.0, bind_addr.1)
            } else {
                format!("could not bind {}:{}: {e}", bind_addr.0, bind_addr.1)
            };
            PgError::new(SqlState::IO_ERROR, msg)
        })?;
        listener.set_nonblocking(true).map_err(|e| PgError::io("standby listener nonblocking", &e))?;
        let addr = listener.local_addr().map_err(|e| PgError::io("standby local_addr", &e))?;
        let mut cfg = cfg;
        if cfg.branch_id.is_none() {
            cfg.branch_id = Some(db.engine().branches().get(&cfg.branch_ref())?.id);
        }
        let current_shared = Shared::new(db, cfg);
        let live = Mutex::new(vec![Arc::downgrade(&current_shared)]);
        let current = Arc::new(RwLock::new(current_shared));
        let stop = Arc::new(AtomicBool::new(false));
        let t_cur = Arc::clone(&current);
        let t_stop = Arc::clone(&stop);
        let accept_thread = std::thread::Builder::new()
            .name("pgarbor-standby-accept".to_string())
            .spawn(move || {
                while !t_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stream.set_nonblocking(false).is_err() || stream.set_nodelay(true).is_err() {
                                continue;
                            }
                            let shared = t_cur.read().unwrap_or_else(|e| e.into_inner()).clone();
                            let Some(permit) = shared.threads.try_acquire() else { continue };
                            let _ = std::thread::Builder::new()
                                .name("pgarbor-standby-conn".to_string())
                                .spawn(move || {
                                    pgarbor_wire::connection::serve_connection(
                                        shared,
                                        pgarbor_wire::transport::Stream::Tcp(stream),
                                        permit,
                                    );
                                });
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
            .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn standby accept thread: {e}")))?;
        Ok(Self {
            addr,
            current,
            live,
            stop,
            accept_thread: Mutex::new(Some(accept_thread)),
        })
    }

    fn swap_db(&self, new_db: Database) -> Result<()> {
        let old = self.current.read().unwrap_or_else(|e| e.into_inner()).clone();
        let mut cfg = old.config.clone();
        cfg.branch_id = Some(new_db.engine().branches().get(&cfg.branch_ref())?.id);
        let next = Shared::new(new_db, cfg);
        {
            let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            live.retain(|w| w.strong_count() > 0);
            live.push(Arc::downgrade(&next));
        }
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = next;
        Ok(())
    }

    fn current_db(&self) -> Database {
        self.current.read().unwrap_or_else(|e| e.into_inner()).db.clone()
    }

    /// Returns `(pinned_dir_roots, has_stale_readers)`.
    fn pinned_snapshot_state(&self) -> (Vec<u64>, bool) {
        let cur = self.current.read().unwrap_or_else(|e| e.into_inner()).clone();
        let mut roots = vec![cur.db.engine().container().superblock().directory_root.0];
        let mut has_stale = false;
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        live.retain(|w| {
            let Some(s) = w.upgrade() else { return false };
            if !Arc::ptr_eq(&s, &cur) {
                has_stale = true;
                roots.push(s.db.engine().container().superblock().directory_root.0);
            }
            true
        });
        roots.sort_unstable();
        roots.dedup();
        (roots, has_stale)
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let mut all: Vec<Arc<Shared>> = Vec::new();
        {
            let cur = self.current.read().unwrap_or_else(|e| e.into_inner()).clone();
            all.push(cur);
        }
        {
            let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            for w in live.drain(..) {
                if let Some(s) = w.upgrade()
                    && !all.iter().any(|existing| Arc::ptr_eq(existing, &s))
                {
                    all.push(s);
                }
            }
        }
        for s in &all {
            s.request_stop();
            s.registry.terminate_all();
        }
        if let Some(h) = self.accept_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
        for s in &all {
            s.registry.close_all_sockets();
        }
    }
}

struct StandbyShared {
    data_path: PathBuf,
    status: Mutex<StandbyStatus>,
    history: Mutex<Vec<HistoryEntry>>,
    fatal_error: Mutex<Option<PgError>>,
    reclaimer: Mutex<StandbyReclaimer>,
    read_server: Mutex<Option<StandbyReadServer>>,
    stop: AtomicBool,
    ready_cv: Condvar,
    ready: Mutex<bool>,
}

/// Running standby follower: connects to a primary replication stream, applies pages atomically
/// with CRC32C and lineage checks, serves read-only SQL queries, and runs independent reclaim.
pub struct StandbyNode {
    shared: Arc<StandbyShared>,
    cfg: StandbyConfig,
    lock_file: Mutex<Option<File>>,
    follower_thread: Mutex<Option<JoinHandle<()>>>,
    reclaim_thread: Mutex<Option<JoinHandle<()>>>,
}

impl StandbyNode {
    pub fn start(cfg: StandbyConfig) -> Result<Self> {
        let primary_addr = parse_primary_url(&cfg.primary_url)?;
        let lock_file = acquire_standby_lock(&cfg.data_path)?;
        let existing_sc = read_sidecar(&cfg.data_path)?;
        let standby_id = cfg
            .standby_id
            .or_else(|| existing_sc.as_ref().map(|s| s.standby_id))
            .unwrap_or_else(random_id16);
        let existing_history = {
            let mut h = read_history_file(&cfg.data_path)?;
            if h.len() > MAX_STANDBY_HISTORY_IN_MEM {
                let drop_n = h.len() - MAX_STANDBY_HISTORY_IN_MEM;
                h.drain(0..drop_n);
            }
            h
        };

        let initial_status = StandbyStatus {
            standby_id,
            db_uuid: existing_sc.as_ref().map(|s| s.db_uuid).unwrap_or([0u8; 16]),
            writer_id: existing_sc.as_ref().map(|s| s.writer_id).unwrap_or([0u8; 16]),
            writer_epoch: existing_sc.as_ref().map(|s| s.writer_epoch).unwrap_or(0),
            page_generation: existing_sc.as_ref().map(|s| s.page_generation).unwrap_or(0),
            applied_commit_seq: existing_sc.as_ref().map(|s| s.commit_seq).unwrap_or(0),
            applied_page_count: existing_sc.as_ref().map(|s| s.page_count).unwrap_or(0),
            history_entries: existing_history.len(),
            connected: false,
            batches_applied: 0,
        };

        let shared = Arc::new(StandbyShared {
            data_path: cfg.data_path.clone(),
            status: Mutex::new(initial_status),
            history: Mutex::new(existing_history),
            fatal_error: Mutex::new(None),
            reclaimer: Mutex::new(StandbyReclaimer::new()),
            read_server: Mutex::new(None),
            stop: AtomicBool::new(false),
            ready_cv: Condvar::new(),
            ready: Mutex::new(false),
        });

        // If the standby file already exists on disk, open the read-only server right away.
        if cfg.data_path.exists() {
            Self::open_or_refresh_read_server(&shared, &cfg)?;
            let mut r = shared.ready.lock().unwrap_or_else(|e| e.into_inner());
            *r = true;
            shared.ready_cv.notify_all();
        }

        let f_shared = Arc::clone(&shared);
        let f_cfg = cfg.clone();
        let follower_thread = std::thread::Builder::new()
            .name("pgarbor-standby-follower".to_string())
            .spawn(move || {
                follower_loop(f_shared, f_cfg, primary_addr, standby_id);
            })
            .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn standby follower: {e}")))?;

        let r_shared = Arc::clone(&shared);
        let r_grace = cfg.reclaim_grace;
        let r_interval = cfg.reclaim_interval;
        let r_report_only = cfg.reclaim_report_only;
        let reclaim_thread = std::thread::Builder::new()
            .name("pgarbor-standby-reclaim".to_string())
            .spawn(move || {
                let mut next_run = Instant::now() + r_interval;
                while !r_shared.stop.load(Ordering::Acquire) {
                    let now = Instant::now();
                    let sleep_for = next_run
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(200));
                    if !sleep_for.is_zero() {
                        std::thread::sleep(sleep_for);
                    }
                    if r_shared.stop.load(Ordering::Acquire) {
                        break;
                    }
                    if Instant::now() < next_run {
                        continue;
                    }
                    next_run = Instant::now() + r_interval;
                    if r_shared.data_path.exists() {
                        let (pinned, has_stale) = r_shared
                            .read_server
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                            .map(StandbyReadServer::pinned_snapshot_state)
                            .unwrap_or_default();
                        let _ = r_shared.reclaimer.lock().unwrap_or_else(|e| e.into_inner()).run_pass(
                            &r_shared.data_path,
                            &pinned,
                            has_stale,
                            Instant::now(),
                            r_grace,
                            r_report_only,
                        );
                    }
                }
            })
            .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("could not spawn standby reclaim thread: {e}")))?;

        Ok(Self {
            shared,
            cfg,
            lock_file: Mutex::new(Some(lock_file)),
            follower_thread: Mutex::new(Some(follower_thread)),
            reclaim_thread: Mutex::new(Some(reclaim_thread)),
        })
    }

    fn open_or_refresh_read_server(shared: &Arc<StandbyShared>, cfg: &StandbyConfig) -> Result<()> {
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

    /// Wait until the initial snapshot is applied (or a fatal divergence error occurs).
    pub fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut ready = self.shared.ready.lock().unwrap_or_else(|e| e.into_inner());
        while !*ready {
            if let Some(err) = self.shared.fatal_error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                return Err(err);
            }
            if self.shared.stop.load(Ordering::Acquire) {
                return Err(PgError::new(SqlState::ADMIN_SHUTDOWN, "standby stopped before becoming ready"));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PgError::new(SqlState::QUERY_CANCELED, "timed out waiting for standby initial snapshot"));
            }
            let (next, _) = self.shared.ready_cv.wait_timeout(ready, deadline - now).unwrap_or_else(|e| e.into_inner());
            ready = next;
        }
        if let Some(err) = self.shared.fatal_error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Err(err);
        }
        Ok(())
    }

    /// Wait until the standby has durably applied at least `target_seq` (or failed loudly).
    pub fn wait_for_commit(&self, target_seq: u64, timeout: Duration) -> Result<StandbyStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(err) = self.fatal_error() {
                return Err(err);
            }
            let st = self.status();
            if st.applied_commit_seq >= target_seq {
                return Ok(st);
            }
            if Instant::now() >= deadline {
                return Err(PgError::new(
                    SqlState::QUERY_CANCELED,
                    format!("timed out waiting for standby to apply commit {target_seq} (at {})", st.applied_commit_seq),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Run one independent reclaim pass immediately against the standby file.
    pub fn run_reclaim_pass(&self) -> Result<ReclaimReport> {
        let (pinned, has_stale) = self
            .shared
            .read_server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(StandbyReadServer::pinned_snapshot_state)
            .unwrap_or_default();
        self.shared.reclaimer.lock().unwrap_or_else(|e| e.into_inner()).run_pass(
            &self.shared.data_path,
            &pinned,
            has_stale,
            Instant::now(),
            self.cfg.reclaim_grace,
            self.cfg.reclaim_report_only,
        )
    }

    pub fn read_addr(&self) -> Option<SocketAddr> {
        self.shared
            .read_server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(StandbyReadServer::addr)
    }

    pub fn read_url(&self, user: &str, database: &str) -> Option<String> {
        let addr = self.read_addr()?;
        let host = if addr.ip().is_unspecified() { "127.0.0.1".to_string() } else { addr.ip().to_string() };
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        Some(format!("postgres://{user}@{host}:{}/{database}?sslmode=disable", addr.port()))
    }

    pub fn latest_db(&self) -> Option<Database> {
        self.shared
            .read_server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(StandbyReadServer::current_db)
    }

    pub fn status(&self) -> StandbyStatus {
        self.shared.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn history(&self) -> Vec<HistoryEntry> {
        self.shared.history.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn fatal_error(&self) -> Option<PgError> {
        self.shared.fatal_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_stopped(&self) -> bool {
        self.shared.stop.load(Ordering::Acquire)
    }

    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.follower_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
        if let Some(h) = self.reclaim_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
        if let Some(srv) = self.shared.read_server.lock().unwrap_or_else(|e| e.into_inner()).take() {
            srv.shutdown();
        }
        // Drop sidecar lock last so `promote` cannot race teardown.
        let _ = self.lock_file.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut r = self.shared.ready.lock().unwrap_or_else(|e| e.into_inner());
        *r = true;
        self.shared.ready_cv.notify_all();
    }
}

impl Drop for StandbyNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn set_fatal(shared: &Arc<StandbyShared>, err: PgError) {
    *shared.fatal_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
    shared.stop.store(true, Ordering::Release);
    let mut r = shared.ready.lock().unwrap_or_else(|e| e.into_inner());
    *r = true;
    shared.ready_cv.notify_all();
}

fn follower_loop(shared: Arc<StandbyShared>, cfg: StandbyConfig, primary_addr: String, standby_id: [u8; 16]) {
    while !shared.stop.load(Ordering::Acquire) {
        match run_follower_session(&shared, &cfg, &primary_addr, standby_id) {
            Ok(()) => break,
            Err(err) => {
                // Lineage divergence, promotion fencing, corruption, or unsupported protocol fail loudly!
                let fatal = matches!(
                    err.sqlstate.code(),
                    "55000" | "XX001" | "XX002" | "0A000" | "08P01"
                );
                if fatal {
                    set_fatal(&shared, err);
                    return;
                }
                shared.status.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                std::thread::sleep(cfg.reconnect_interval);
            }
        }
    }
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

fn run_follower_session(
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

    let mut is_full = welcome.mode == MODE_FULL;
    let (mut cur_slot, mut cur_seq, mut cur_page_count) = if !is_full && shared.data_path.exists() {
        let (slot, sb) = read_active_slot_from_file(&shared.data_path)?;
        if sb.db_uuid.0 != welcome.db_uuid || sb.page_size != welcome.page_size {
            return Err(diverged_err("standby file identity does not match primary Welcome"));
        }
        (slot, sb.commit_seq.0, sb.page_count)
    } else {
        is_full = true;
        (0usize, 0u64, 0u64)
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
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    while !shared.stop.load(Ordering::Acquire) {
        let frame = match recv_repl_frame_poll(&mut stream) {
            Ok(Some(Some(f))) => f,
            Ok(Some(None)) => continue,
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
                if !is_full && page_id <= cur_page_count {
                    return Err(diverged_err(format!(
                        "incremental stream attempted to overwrite existing page {page_id} (applied page_count {cur_page_count})"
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
                if pending_pages.len() as u64 != batch.pages_sent {
                    return Err(protocol_err(format!(
                        "CommitBatch pages_sent mismatch: expected {}, received {}",
                        batch.pages_sent,
                        pending_pages.len()
                    )));
                }
                pending_bytes = 0;
                if !is_full && batch.commit_seq < cur_seq {
                    return Err(diverged_err(format!(
                        "CommitBatch commit_seq {} regressed below applied {}",
                        batch.commit_seq, cur_seq
                    )));
                }
                if !is_full && batch.page_count < cur_page_count {
                    return Err(diverged_err(format!(
                        "CommitBatch page_count {} regressed below applied {}",
                        batch.page_count, cur_page_count
                    )));
                }
                let mut prev_hseq = 0u64;
                for h in &batch.history_entries {
                    if h.commit_seq > batch.commit_seq || h.data_root > batch.page_count || h.directory_root > batch.page_count {
                        return Err(PgError::corruption("history entry references out-of-range commit or root"));
                    }
                    if h.extra_databases.iter().any(|&(_, r)| r > batch.page_count) {
                        return Err(PgError::corruption("history entry references out-of-range extra database root"));
                    }
                    if h.commit_seq < prev_hseq {
                        return Err(PgError::corruption("history entries out of commit order"));
                    }
                    prev_hseq = h.commit_seq;
                }

                // Apply atomically (serialized with reclaim so slots never race a punch pass).
                let _reclaim_guard = shared.reclaimer.lock().unwrap_or_else(|e| e.into_inner());
                let next_slot = if is_full {
                    let tmp = sibling_path(&shared.data_path, REPL_TEMP_SUFFIX);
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
                    let data_dir = parent_dir(&shared.data_path);
                    if crate::object_store::remove_stale_wal_sidecars(&shared.data_path)? {
                        OsVfs
                            .sync_dir(&data_dir)
                            .map_err(|e| PgError::io("standby dir sync after wal unlink", &e))?;
                    }
                    OsVfs
                        .rename(&tmp, &shared.data_path)
                        .map_err(|e| PgError::io("standby atomic rename", &e))?;
                    let _ = crate::object_store::remove_stale_wal_sidecars(&shared.data_path)?;
                    OsVfs
                        .sync_dir(&data_dir)
                        .map_err(|e| PgError::io("standby dir sync", &e))?;
                    is_full = false;
                    0usize
                } else {
                    let f = OsVfs
                        .open(&shared.data_path, OpenMode::ReadWrite)
                        .map_err(|e| PgError::io("standby open for append", &e))?;
                    for (pid, raw) in pending_pages.drain(..) {
                        if pid <= cur_page_count || pid > batch.page_count {
                            return Err(PgError::corruption("incremental page id out of allowed range"));
                        }
                        f.write_all_at(page_offset(welcome.page_size, PageId(pid)), &raw)
                            .map_err(|e| PgError::io("standby page write", &e))?;
                    }
                    let target_len = file_len_for(welcome.page_size, batch.page_count);
                    f.set_len(target_len).map_err(|e| PgError::io("standby set_len", &e))?;
                    f.sync_data().map_err(|e| PgError::io("standby page sync", &e))?;
                    let slot = 1 - cur_slot;
                    let slot_off = (slot * SUPERBLOCK_SLOT_SIZE) as u64;
                    f.write_all_at(slot_off, &batch.superblock_image)
                        .map_err(|e| PgError::io("standby superblock write", &e))?;
                    f.sync_data().map_err(|e| PgError::io("standby superblock sync", &e))?;
                    slot
                };

                cur_slot = next_slot;
                cur_seq = batch.commit_seq;
                cur_page_count = batch.page_count;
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
            }
            ReplFrame::Ping => {}
            ReplFrame::Bye => return Ok(()),
            ReplFrame::Auth { .. } | ReplFrame::Hello(_) | ReplFrame::Ack(_) | ReplFrame::Welcome(_) => {
                return Err(protocol_err("unexpected client frame received from primary"));
            }
        }
    }
    let _ = send_repl_frame(&mut stream, &ReplFrame::Bye);
    let _ = stream.flush();
    Ok(())
}

// ---- Promote standby cleanly to writable primary ----

/// Promote a stopped standby `.pga` file into a writable primary.
pub fn promote_file(data_path: &Path, verify: VerifyLevel) -> Result<PromoteReport> {
    let _lock = acquire_standby_lock(data_path)?;
    let pending_history = read_history_file(data_path)?;
    let db = Database::open(
        data_path,
        OpenOptions { read_only: false, verify, ..OpenOptions::default() },
    )?;
    let report = promote_database_with_history(&db, &pending_history)?;
    db.close()?;
    let state_path = sibling_path(data_path, STANDBY_STATE_SUFFIX);
    let _ = std::fs::remove_file(state_path);
    Ok(report)
}

/// Promote an open writable `Database` handle by bumping `writer_id` and `writer_epoch` and
/// fencing off the prior primary's lineage.
pub fn promote_database(db: &Database) -> Result<PromoteReport> {
    promote_database_with_history(db, &[])
}

pub(crate) fn promote_database_with_history(db: &Database, pending_history: &[HistoryEntry]) -> Result<PromoteReport> {
    let container = db.engine().container();
    if container.is_read_only() {
        return Err(PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "cannot promote a read-only database handle",
        ));
    }
    let mut w = container.begin_write()?;
    let base_sb = *w.base_superblock();
    let next_seq = w.commit_seq().0;
    let dir_root = w.directory_root();
    let mut t = w.tree(dir_root);
    let cur = read_identity_from_kv(&t, base_sb.db_uuid.0, base_sb.commit_seq.0, base_sb.page_count)?;
    let mut new_writer_id = random_id16();
    while new_writer_id == cur.writer_id {
        new_writer_id = random_id16();
    }
    let new_epoch = cur
        .writer_epoch
        .checked_add(1)
        .ok_or_else(|| PgError::internal("writer epoch overflow"))?;

    let new_history = vec![WriterHistoryEntry { writer_id: new_writer_id, max_commit_seq: next_seq }];
    let mut promoted_from = Vec::with_capacity(40);
    promoted_from.extend_from_slice(&cur.writer_id);
    promoted_from.extend_from_slice(&cur.writer_epoch.to_le_bytes());
    promoted_from.extend_from_slice(&base_sb.commit_seq.0.to_le_bytes());
    promoted_from.extend_from_slice(&cur.page_generation.to_le_bytes());

    t.put(META_WRITER_ID, &new_writer_id)?;
    t.put(META_WRITER_EPOCH, &new_epoch.to_le_bytes())?;
    t.put(META_PAGE_GENERATION, &cur.page_generation.to_le_bytes())?;
    t.put(META_WRITER_HISTORY, &encode_writer_history(&new_history))?;
    t.put(META_PROMOTED_FROM, &promoted_from)?;
    t.put(META_STANDBY_MODE, &[0])?;

    let imported = import_canonical_history(&mut t, pending_history)?;
    let new_dir = t.root();
    w.set_directory_root(new_dir);
    if imported > 0 {
        w.require_feature(FEATURE_HISTORY_RECLAIM);
    }
    let committed_seq = w.commit()?;
    Ok(PromoteReport {
        old_writer_id: cur.writer_id,
        new_writer_id,
        old_writer_epoch: cur.writer_epoch,
        new_writer_epoch: new_epoch,
        page_generation: cur.page_generation,
        commit_seq: committed_seq.0,
        history_entries_imported: imported,
    })
}
