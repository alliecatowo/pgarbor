//! Standby read-only PostgreSQL v3 listener (`StandbyReadServer`).
//! Swaps read-only `Database` handles per replication batch while keeping pre-swap readers pinned.
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use pgarbor::Database;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_wire::shared::Shared;
use pgarbor_wire::{ListenAddr, ServerConfig};

pub(super) struct StandbyReadServer {
    addr: SocketAddr,
    current: Arc<RwLock<Arc<Shared>>>,
    /// Tracks all previously swapped `Shared` instances so active pre-swap readers remain pinned
    /// against reclaim hole-punching and are cleanly terminated on shutdown.
    live: Mutex<Vec<Weak<Shared>>>,
    stop: Arc<AtomicBool>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl StandbyReadServer {
    pub(super) fn start(db: Database, cfg: ServerConfig) -> Result<Self> {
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

    pub(super) fn swap_db(&self, new_db: Database) -> Result<()> {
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

    pub(super) fn current_db(&self) -> Database {
        self.current.read().unwrap_or_else(|e| e.into_inner()).db.clone()
    }

    /// Returns `(pinned_dir_roots, has_stale_readers)`.
    pub(super) fn pinned_snapshot_state(&self) -> (Vec<u64>, bool) {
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

    pub(super) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(super) fn shutdown(&self) {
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
        let accept_thread = self.accept_thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = accept_thread {
            let _ = h.join();
        }
        for s in &all {
            s.registry.close_all_sockets();
        }
    }
}
