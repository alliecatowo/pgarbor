//! Control socket of a serving process (lease CLI-24). Lets `pgarbor branch exec` obtain a listener
//! for ANY branch of a database that a long-running `pgarbor serve` has locked, and tells diagnostics
//! what is being served. Unix only (`#[cfg(unix)]`; on other targets `start` returns `0A000`).
//!
//! The socket uses newline-delimited JSON. A successful `listen` connection remains open for the
//! lifetime of the lease; closing it releases the listener reference.
#[cfg(not(unix))]
use pgarbor_common::PgError;
use std::path::PathBuf;

use pgarbor::Database;
use pgarbor_common::BranchId;
use pgarbor_wire::ServerConfig;

use crate::ctx::CliError;
#[cfg(unix)]
use crate::paths::BoundBranch;

/// Everything the control server needs to start on-demand listeners that match the primary.
// CONTRACT
#[derive(Clone, Debug)]
pub struct ControlConfig {
    pub db_path: PathBuf,
    /// Name of the branch served by the primary listener, when it started.
    pub primary_branch: String,
    /// Identity of that branch.
    pub primary_branch_id: BranchId,
    pub primary_host: String,
    pub primary_port: u16,
    /// Template for on-demand listeners (auth policy, limits, default GUCs); `branch`/`listen` are
    /// overwritten per request.
    pub template: ServerConfig,
}

/// The running control server (fields private to the implementation).
pub struct ControlServer {
    #[cfg(unix)]
    state: std::sync::Arc<UnixState>,
    #[cfg(unix)]
    accept_thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    #[cfg(unix)]
    info: std::sync::Arc<std::sync::Mutex<crate::reports::ServeInfo>>,
    #[cfg(unix)]
    socket_path: PathBuf,
    #[cfg(unix)]
    _private: (),
    #[cfg(not(unix))]
    pub(crate) _private: (),
}

#[cfg(unix)]
pub(super) struct UnixState {
    stopped: std::sync::atomic::AtomicBool,
    db: Database,
    cfg: ControlConfig,
    entries: std::sync::Mutex<std::collections::HashMap<BranchId, OnDemand>>,
    workers: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
}

#[cfg(unix)]
pub(super) struct OnDemand {
    /// The branch's name when the listener started.
    branch: String,
    server: pgarbor_wire::Server,
    leases: usize,
    host: String,
    port: u16,
}

#[cfg(unix)]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    op: String,
    #[serde(default)]
    branch: Option<String>,
    /// Branch identity from a handle (`listen`).
    #[serde(default)]
    branch_id: Option<String>,
    /// Name the handle remembers, for the error when that branch is gone (`listen`).
    #[serde(default)]
    branch_hint: Option<String>,
    /// Database that identity belongs to (`listen`).
    #[serde(default)]
    db_uuid: Option<String>,
    /// Payload of the `branch` op.
    #[serde(default)]
    request: Option<crate::branch_ops::Forwarded>,
}

#[cfg(unix)]
pub(super) fn error_response(message: &str, exit: u8) -> serde_json::Value {
    serde_json::json!({"ok":false,"error":message,"exit":exit})
}

/// `error_response` carrying everything the client prints: hint, detail and SQLSTATE.
#[cfg(unix)]
pub(super) fn failure_response(error: &CliError) -> serde_json::Value {
    let mut response = error_response(&error.message, error.exit.code());
    if let Some(object) = response.as_object_mut() {
        for (key, value) in [("hint", &error.hint), ("detail", &error.detail), ("sqlstate", &error.sqlstate)] {
            if let Some(value) = value {
                object.insert(key.into(), value.as_str().into());
            }
        }
    }
    response
}

#[cfg(unix)]
pub(super) fn parse_request(line: &str) -> Option<Request> {
    serde_json::from_str(line).ok()
}

#[cfg(unix)]
pub(super) fn success_response(host: &str, port: u16, on_demand: bool) -> serde_json::Value {
    serde_json::json!({"ok":true,"host":host,"port":port,"on_demand":on_demand})
}

/// Add the branch's current name to a `listen` reply.
#[cfg(unix)]
pub(super) fn named(mut response: serde_json::Value, branch: &str, tls: pgarbor_wire::TlsPolicy) -> serde_json::Value {
    if let Some(object) = response.as_object_mut() {
        object.insert("branch".into(), branch.into());
        if tls == pgarbor_wire::TlsPolicy::Required {
            object.insert("tls_required".into(), true.into());
        }
    }
    response
}

/// The active branch a `listen` request asks for, chosen as an owning command would choose it.
#[cfg(unix)]
pub(super) fn resolve_listen_branch(db: &Database, req: &Request) -> Result<BoundBranch, CliError> {
    if let Some(uuid) = &req.db_uuid {
        crate::paths::check_handle_database(uuid, &db.engine().container().db_uuid().to_hyphenated())?;
    }
    if req.branch.as_deref() == Some("") {
        return Err(CliError::not_found("branch \"\" does not exist"));
    }
    let name = req.branch.as_deref();
    let id = req.branch_id.as_deref();
    let branches = db.list_branches(false)?;
    let hint = req.branch_hint.as_deref().or(id).unwrap_or_default();
    let branch = crate::paths::select_branch(&branches, name, id.map(|id| (id, hint)))?;
    crate::paths::find_active(&branches, &branch).map_err(|e| crate::cmd::branch::hints::explain_branch_error(e, db, false))
}

/// The running listeners, primary first, each with its branch's current name.
///
/// Lock order: `entries` before the serve info.
#[cfg(unix)]
pub(super) fn listener_records(
    state: &UnixState,
    entries: &std::collections::HashMap<BranchId, OnDemand>,
) -> Vec<crate::reports::ListenerInfo> {
    let branches = state.db.list_branches(false).unwrap_or_default();
    let record = |id: &BranchId, started_as: &str, host: &str, port: u16| {
        let id = id.to_hyphenated();
        let current = branches.iter().find(|b| b.id == id).map_or(started_as, |b| b.name.as_str());
        crate::reports::ListenerInfo {
            branch: current.to_owned(),
            branch_id: Some(id),
            host: host.to_owned(),
            port,
            socket_dir: None,
            on_demand: true,
        }
    };
    let cfg = &state.cfg;
    let mut out = vec![crate::reports::ListenerInfo {
        socket_dir: primary_socket_dir(cfg),
        on_demand: false,
        ..record(&cfg.primary_branch_id, &cfg.primary_branch, &cfg.primary_host, cfg.primary_port)
    }];
    out.extend(entries.iter().map(|(id, e)| record(id, &e.branch, &e.host, e.port)));
    out
}

#[cfg(unix)]
fn primary_socket_dir(cfg: &ControlConfig) -> Option<String> {
    cfg.template.listen.iter().find_map(|addr| match addr {
        pgarbor_wire::ListenAddr::Unix { dir, .. } => Some(dir.display().to_string()),
        pgarbor_wire::ListenAddr::Tcp { .. } => None,
    })
}

impl ControlServer {
    /// Bind the socket and start serving (module docs).
    pub fn start(db: Database, cfg: ControlConfig) -> Result<ControlServer, CliError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut info = crate::serve_registry::read_info(&cfg.db_path)?
                .ok_or_else(|| CliError::failure("serve info is missing or stale"))?;
            let socket_path = crate::serve_registry::control_socket_path(&cfg.db_path);
            if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                if crate::serve_registry::is_fallback_socket_path(&cfg.db_path, &socket_path) {
                    crate::serve_registry::ensure_private_runtime_dir(parent)?;
                } else {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| CliError::io("create control socket directory", &e))?;
                }
            }
            let listener = bind_control_socket(&socket_path)?;
            if let Err(e) = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)) {
                let _ = crate::serve_registry::remove_socket_if_socket(&socket_path);
                return Err(CliError::io("set control socket permissions", &e));
            }
            if let Err(e) = listener.set_nonblocking(true) {
                let _ = crate::serve_registry::remove_socket_if_socket(&socket_path);
                return Err(CliError::io("configure control socket", &e));
            }
            let bound_id = socket_identity(&socket_path);
            info.control = Some(crate::reports::ControlEndpoint {
                unix_path: socket_path.display().to_string(),
            });
            if let Err(e) = crate::serve_registry::write_info(&cfg.db_path, &info) {
                remove_bound_socket(&socket_path, bound_id);
                return Err(e);
            }
            let info = std::sync::Arc::new(std::sync::Mutex::new(info));
            let state = std::sync::Arc::new(UnixState {
                stopped: std::sync::atomic::AtomicBool::new(false),
                db,
                cfg,
                entries: std::sync::Mutex::new(std::collections::HashMap::new()),
                workers: std::sync::Mutex::new(Vec::new()),
            });
            // Branch names change without any listener changing (`pgarbor_rename_branch`).
            let hook_state = std::sync::Arc::downgrade(&state);
            let hook_info = std::sync::Arc::downgrade(&info);
            state.db.on_branch_renamed(move || {
                let (Some(state), Some(info)) = (hook_state.upgrade(), hook_info.upgrade()) else { return false };
                relabel_info(&info, &state);
                !state.stopped.load(std::sync::atomic::Ordering::Acquire)
            });
            relabel_info(&info, &state);
            let thread_state = std::sync::Arc::clone(&state);
            let thread_info = std::sync::Arc::clone(&info);
            let path_for_thread = socket_path.clone();
            let accept_thread = match std::thread::Builder::new().name("pgarbor-control".into()).spawn(move || {
                while !thread_state.stopped.load(std::sync::atomic::Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if !crate::serve_registry::peer_uid_matches_self(&stream) {
                                continue;
                            }
                            let st = std::sync::Arc::clone(&thread_state);
                            let inf = std::sync::Arc::clone(&thread_info);
                            if let Ok(worker) = std::thread::Builder::new()
                                .name("pgarbor-control-client".into())
                                .spawn(move || serve_connection(stream, st, inf))
                                && let Ok(mut workers) = thread_state.workers.lock() {
                                    let mut active = Vec::with_capacity(workers.len() + 1);
                                    for handle in workers.drain(..) {
                                        if handle.is_finished() {
                                            let _ = handle.join();
                                        } else {
                                            active.push(handle);
                                        }
                                    }
                                    active.push(worker);
                                    *workers = active;
                                }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
                    }
                }
                remove_bound_socket(&path_for_thread, bound_id);
            }) {
                Ok(handle) => handle,
                Err(e) => {
                    if let Ok(mut record) = info.lock() {
                        record.control = None;
                        let _ = crate::serve_registry::write_info(&state.cfg.db_path, &record);
                    }
                    remove_bound_socket(&socket_path, bound_id);
                    return Err(CliError::io("start control socket thread", &e));
                }
            };
            Ok(ControlServer {
                state,
                accept_thread: std::sync::Mutex::new(Some(accept_thread)),
                info,
                socket_path,
                _private: (),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (db, cfg);
            Err(CliError::from(PgError::unimplemented("CLI-24", "Unix control sockets are unavailable")))
        }
    }

    /// Stop everything started by this control server (module docs). Idempotent.
    pub fn stop(&self) -> Result<(), CliError> {
        #[cfg(unix)]
        {
            let already_stopped = self.state.stopped.swap(true, std::sync::atomic::Ordering::AcqRel);
            if let Ok(mut slot) = self.accept_thread.lock()
                && let Some(thread) = slot.take() {
                    let _ = thread.join();
                }
            if let Ok(mut entries) = self.state.entries.lock() {
                for (_, entry) in entries.drain() {
                    let _ = entry.server.shutdown();
                }
            }
            if let Ok(mut workers) = self.state.workers.lock() {
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
            }
            let _ = crate::serve_registry::remove_socket_if_socket(&self.socket_path);
            if !already_stopped {
                let listeners = self.listeners();
                let mut info = self
                    .info
                    .lock()
                    .map_err(|_| CliError::internal("serve info lock poisoned"))?;
                info.control = None;
                info.listeners = listeners;
                crate::serve_registry::write_info(&self.state.cfg.db_path, &info)?;
            }
            Ok(())
        }
        #[cfg(not(unix))]
        { Ok(()) }
    }

    /// Current `ServeInfo.listeners` (primary + on-demand) for rewriting the info file.
    pub fn listeners(&self) -> Vec<crate::reports::ListenerInfo> {
        #[cfg(unix)]
        {
            let entries = self.state.entries.lock().unwrap_or_else(|e| e.into_inner());
            listener_records(&self.state, &entries)
        }
        #[cfg(not(unix))]
        { Vec::new() }
    }
}

#[cfg(unix)]
impl Drop for ControlServer {
    fn drop(&mut self) { let _ = self.stop(); }
}

#[cfg(unix)]
#[path = "control_unix.rs"]
mod unix;
#[cfg(unix)]
use unix::{bind_control_socket, relabel_info, remove_bound_socket, serve_connection, socket_identity};

#[cfg(all(test, unix))]
#[path = "control_tests.rs"]
mod tests;
