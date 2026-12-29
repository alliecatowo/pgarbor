//! Control socket of a serving process (lease CLI-24). Lets `pgarbor branch exec` obtain a listener
//! for ANY branch of a database that a long-running `pgarbor serve` has locked, and tells diagnostics
//! what is being served. Unix only (`#[cfg(unix)]`; on other targets `start` returns `0A000`).
//!
//! The socket uses newline-delimited JSON. A successful `listen` connection remains open for the
//! lifetime of the lease; closing it releases the listener reference.
#[cfg(not(unix))]
use pgarbor_common::PgError;
#[cfg(unix)]
use std::io::Read;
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
struct UnixState {
    stopped: std::sync::atomic::AtomicBool,
    db: Database,
    cfg: ControlConfig,
    entries: std::sync::Mutex<std::collections::HashMap<BranchId, OnDemand>>,
    workers: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
}

#[cfg(unix)]
struct OnDemand {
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
struct Request {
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
fn error_response(message: &str, exit: u8) -> serde_json::Value {
    serde_json::json!({"ok":false,"error":message,"exit":exit})
}

/// `error_response` carrying everything the client prints: hint, detail and SQLSTATE.
#[cfg(unix)]
fn failure_response(error: &CliError) -> serde_json::Value {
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
fn parse_request(line: &str) -> Option<Request> {
    serde_json::from_str(line).ok()
}

#[cfg(unix)]
fn success_response(host: &str, port: u16, on_demand: bool) -> serde_json::Value {
    serde_json::json!({"ok":true,"host":host,"port":port,"on_demand":on_demand})
}

/// Add the branch's current name to a `listen` reply.
#[cfg(unix)]
fn named(mut response: serde_json::Value, branch: &str, tls: pgarbor_wire::TlsPolicy) -> serde_json::Value {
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
fn resolve_listen_branch(db: &Database, req: &Request) -> Result<BoundBranch, CliError> {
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
fn listener_records(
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
                            {
                                if let Ok(mut workers) = thread_state.workers.lock() {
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
            if let Ok(mut slot) = self.accept_thread.lock() {
                if let Some(thread) = slot.take() {
                    let _ = thread.join();
                }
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
fn socket_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_socket().then_some((meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn remove_bound_socket(path: &std::path::Path, expected: Option<(u64, u64)>) {
    if let Some(id) = expected {
        if socket_identity(path) == Some(id) {
            let _ = crate::serve_registry::remove_socket_if_socket(path);
        }
    }
}

#[cfg(unix)]
fn bind_control_socket(path: &std::path::Path) -> Result<std::os::unix::net::UnixListener, CliError> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    match std::fs::symlink_metadata(path) {
        Ok(original) => {
            if !original.file_type().is_socket() {
                return Err(CliError::refused(format!(
                    "control socket path \"{}\" exists and is not a socket",
                    path.display()
                )));
            }
            match UnixStream::connect(path) {
                Ok(_) => {
                    return Err(CliError::io(
                        "bind control socket",
                        &std::io::Error::from(std::io::ErrorKind::AddrInUse),
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Err(e) => return Err(CliError::io("inspect existing control socket", &e)),
            }
            let current = std::fs::symlink_metadata(path)
                .map_err(|e| CliError::io("inspect control socket", &e))?;
            if !current.file_type().is_socket()
                || current.dev() != original.dev()
                || current.ino() != original.ino()
            {
                return Err(CliError::refused(format!(
                    "control socket \"{}\" changed during probe",
                    path.display()
                )));
            }
            std::fs::remove_file(path)
                .map_err(|e| CliError::io("remove stale control socket", &e))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(CliError::io("inspect control socket", &e)),
    }
    UnixListener::bind(path).map_err(|e| CliError::io("bind control socket", &e))
}

#[cfg(unix)]
fn rewrite_info(info: &std::sync::Arc<std::sync::Mutex<crate::reports::ServeInfo>>, state: &UnixState) {
    let Ok(entries) = state.entries.lock() else { return };
    if let Ok(mut record) = info.lock() {
        record.listeners = listener_records(state, &entries);
        let _ = crate::serve_registry::write_info(&state.cfg.db_path, &record);
    }
}

/// Give the recorded listeners their branches' current names after a rename. It leaves `entries`
/// alone: a forwarded branch command renames while holding it.
#[cfg(unix)]
fn relabel_info(info: &std::sync::Mutex<crate::reports::ServeInfo>, state: &UnixState) {
    let Ok(mut record) = info.lock() else { return };
    if state.stopped.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let branches = state.db.list_branches(false).unwrap_or_default();
    for listener in &mut record.listeners {
        let id = listener.branch_id.as_deref();
        if let Some(branch) = branches.iter().find(|b| Some(b.id.as_str()) == id) {
            listener.branch.clone_from(&branch.name);
        }
    }
    let _ = crate::serve_registry::write_info(&state.cfg.db_path, &record);
}

/// Run a forwarded branch command on the served database.
#[cfg(unix)]
fn run_branch_op(
    state: &UnixState,
    forwarded: &crate::branch_ops::Forwarded,
) -> serde_json::Value {
    // Held across the operation so that no listener can start on a branch while it changes.
    let Ok(entries) = state.entries.lock() else {
        return error_response("control server unavailable", 1);
    };
    // A branch in use by a listener keeps the name its clients were given, and stays.
    if let Some(name) = forwarded.op.removes_name() {
        let bound = state.db.list_branches(false).map_err(CliError::from)
            .and_then(|branches| crate::paths::find_active(&branches, name));
        // A name that does not resolve is reported by the command itself.
        if bound.is_ok_and(|b| b.id == state.cfg.primary_branch_id || entries.contains_key(&b.id)) {
            return crate::branch_ops::reply(
                Vec::new(),
                Err(CliError::refused(format!("branch \"{name}\" has a listener in the serving process"))
                    .with_hint("stop pgarbor serve, or wait for branch exec on this branch to finish")),
            );
        }
    }
    // Apply changes rows, not branches, and may wait for a client's table locks: do not keep
    // listeners waiting on it.
    let entries = (!matches!(forwarded.op, crate::branch_ops::BranchOp::Apply { .. })).then_some(entries);
    let response = crate::branch_ops::serve(&state.db, forwarded);
    drop(entries);
    response
}

#[cfg(unix)]
fn serve_connection(
    mut stream: std::os::unix::net::UnixStream,
    state: std::sync::Arc<UnixState>,
    info: std::sync::Arc<std::sync::Mutex<crate::reports::ServeInfo>>,
) {
    use std::io::{BufRead, BufReader, Write};
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(100)));
    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(_) => return,
    };
    let mut bytes = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if state.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let remaining = 65_537usize.saturating_sub(bytes.len()) as u64;
        if remaining == 0 {
            return;
        }
        match (&mut reader).take(remaining).read_until(b'\n', &mut bytes) {
            Ok(0) => return,
            Ok(_) => {
                if bytes.len() > 65_536 {
                    return;
                }
                if bytes.last() == Some(&b'\n') {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                if std::time::Instant::now() >= deadline {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let line = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => {
            let _ = writeln!(stream, "{}", error_response("bad request", 1));
            let _ = stream.flush();
            return;
        }
    };
    let req = match parse_request(line.trim_end_matches(['\r', '\n'])) {
        Some(r) => r,
        None => {
            let _ = writeln!(stream, "{}", error_response("bad request", 1));
            let _ = stream.flush();
            return;
        }
    };
    let mut lease_branch: Option<BoundBranch> = None;
    let response = match req.op.as_str() {
        "ping" => serde_json::json!({"ok":true,"pid":std::process::id()}),
        "status" => match info.lock() {
            Ok(i) => serde_json::json!({"ok":true,"info":&*i}),
            Err(_) => error_response("control server unavailable", 1),
        },
        "branch" => match req.request {
            Some(forwarded) => run_branch_op(&state, &forwarded),
            None => error_response("bad request", 1),
        },
        "listen" => {
            // Held from the lookup on, so that run_branch_op cannot take the branch away meanwhile.
            let mut entries = match state.entries.lock() {
                Ok(v) => v,
                Err(_) => {
                    let _ = writeln!(stream, "{}", error_response("control server unavailable", 1));
                    let _ = stream.flush();
                    return;
                }
            };
            let bound = match resolve_listen_branch(&state.db, &req) {
                Ok(bound) => bound,
                Err(e) => {
                    let _ = writeln!(stream, "{}", failure_response(&e));
                    let _ = stream.flush();
                    return;
                }
            };
            if bound.id == state.cfg.primary_branch_id {
                let response = success_response(&state.cfg.primary_host, state.cfg.primary_port, false);
                let _ = writeln!(stream, "{}", named(response, &bound.name, state.cfg.template.tls));
                let _ = stream.flush();
                return;
            }
            if let Some(entry) = entries.get_mut(&bound.id) {
                entry.leases += 1;
                lease_branch = Some(bound);
                success_response(&entry.host, entry.port, true)
            } else {
                let mut config = state.cfg.template.clone();
                config.branch = bound.name.clone();
                config.branch_id = Some(bound.id);
                config.listen = vec![pgarbor_wire::ListenAddr::Tcp { host: "127.0.0.1".into(), port: 0 }];
                config.allow_nonloopback = false;
                match pgarbor_wire::Server::start(state.db.clone(), config) {
                    Ok(server) => match server.tcp_addr() {
                        Some(addr) => {
                            let host = "127.0.0.1".to_string();
                            let port = addr.port();
                            entries.insert(bound.id, OnDemand { branch: bound.name.clone(), server, leases: 1, host: host.clone(), port });
                            lease_branch = Some(bound);
                            drop(entries);
                            rewrite_info(&info, &state);
                            success_response(&host, port, true)
                        }
                        None => {
                            let _ = server.shutdown();
                            error_response("listener did not bind TCP", 1)
                        }
                    },
                    Err(e) => failure_response(&CliError::from(e)),
                }
            }
        }
        _ => {
            let _ = writeln!(stream, "{}", error_response("bad request", 1));
            let _ = stream.flush();
            return;
        }
    };
    let is_lease = lease_branch.is_some()
        && response.get("on_demand").and_then(serde_json::Value::as_bool) == Some(true)
        && response.get("ok").and_then(serde_json::Value::as_bool) == Some(true);
    let response = match &lease_branch {
        Some(bound) => named(response, &bound.name, state.cfg.template.tls),
        None => response,
    };
    let _ = writeln!(stream, "{response}");
    let _ = stream.flush();
    if !is_lease {
        return;
    }
    // Remain connected as the reference-count lease; poll so stop() can join this worker.
    let mut byte = [0u8; 1];
    loop {
        if state.stopped.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if let (Some(bound), Ok(mut entries)) = (lease_branch, state.entries.lock()) {
        let stop_server = if let Some(entry) = entries.get_mut(&bound.id) {
            entry.leases = entry.leases.saturating_sub(1);
            if entry.leases == 0 {
                entries.remove(&bound.id)
            } else {
                None
            }
        } else {
            None
        };
        drop(entries);
        if let Some(entry) = stop_server {
            let _ = entry.server.shutdown();
        }
        if !state.stopped.load(std::sync::atomic::Ordering::Acquire) {
            rewrite_info(&info, &state);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn request_parser_accepts_known_shapes_and_rejects_bad_json() {
        assert_eq!(parse_request(r#"{"op":"ping"}"#).map(|r| r.op), Some("ping".into()));
        assert_eq!(parse_request(r#"{"op":"listen","branch":"feature"}"#).and_then(|r| r.branch), Some("feature".into()));
        assert!(parse_request("not json").is_none());
        assert!(parse_request(r#"{"op":"ping","extra":true}"#).is_none());
    }

    #[test]
    fn explicit_empty_branch_is_not_the_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("test.pga"), pgarbor::OpenOptions::default())
            .expect("create database");
        let listen = |request: serde_json::Value| {
            resolve_listen_branch(&db, &serde_json::from_value(request).expect("request")).map(|bound| bound.name)
        };
        assert_eq!(listen(serde_json::json!({"op":"listen"})).expect("default"), "main");
        assert!(listen(serde_json::json!({"op":"listen","branch":""})).is_err());
    }

    #[test]
    fn response_builders_have_protocol_fields() {
        assert_eq!(success_response("127.0.0.1", 5432, true), serde_json::json!({"ok":true,"host":"127.0.0.1","port":5432,"on_demand":true}));
        assert_eq!(error_response("missing", 5), serde_json::json!({"ok":false,"error":"missing","exit":5}));
    }

    #[test]
    fn primary_socket_dir_reads_unix_listener_from_template() {
        let mut template = ServerConfig::loopback("main");
        let cfg_without = ControlConfig {
            db_path: PathBuf::from("test.pga"),
            primary_branch: "main".into(),
            primary_branch_id: BranchId::default(),
            primary_host: "127.0.0.1".into(),
            primary_port: 5432,
            template: template.clone(),
        };
        assert_eq!(primary_socket_dir(&cfg_without), None);
        template.listen.push(pgarbor_wire::ListenAddr::Unix { dir: PathBuf::from("/tmp/pgsock"), port: 5432 });
        let cfg_with = ControlConfig { template, ..cfg_without };
        assert_eq!(primary_socket_dir(&cfg_with), Some("/tmp/pgsock".to_owned()));
    }

    #[test]
    fn serve_info_follows_a_sql_rename_of_the_served_branch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.pga");
        let db = Database::create(&path, Default::default()).expect("create");
        let main = db.list_branches(false).expect("branches").remove(0);
        let served = crate::reports::ListenerInfo {
            branch: main.name.clone(),
            branch_id: Some(main.id.clone()),
            host: "127.0.0.1".into(),
            port: 5432,
            socket_dir: None,
            on_demand: false,
        };
        let info = crate::reports::ServeInfo {
            format: crate::serve_registry::INFO_FORMAT.into(),
            pid: std::process::id(),
            db_path: path.display().to_string(),
            db_uuid: db.engine().container().db_uuid().to_hyphenated(),
            started_unix_ms: 0,
            listeners: vec![served],
            control: None,
            branch_routing: false,
            auto_branch: false,
        };
        crate::serve_registry::write_info(&path, &info).expect("write");
        let control = ControlServer::start(
            db.clone(),
            ControlConfig {
                db_path: path.clone(),
                primary_branch: main.name.clone(),
                primary_branch_id: BranchId::parse(&main.id).expect("id"),
                primary_host: "127.0.0.1".into(),
                primary_port: 5432,
                template: ServerConfig::loopback("main"),
            },
        )
        .expect("control");
        let mut session = db.session("main", Default::default()).expect("session");
        for sql in ["SELECT pgarbor_rename_branch('main', 'trunk')", "SELECT pgarbor_create_branch('main', 'trunk')"] {
            session.simple_query(sql).expect(sql);
        }
        let read = crate::serve_registry::read_info(&path).expect("read").expect("live");
        assert_eq!(read.listeners[0].branch, "trunk");
        control.stop().expect("stop");
    }

    #[test]
    fn bind_control_socket_refuses_non_socket_and_replaces_stale_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reg = dir.path().join("db.serve.sock");
        std::fs::write(&reg, b"do-not-delete").expect("write");
        assert!(bind_control_socket(&reg).is_err());
        assert_eq!(std::fs::read(&reg).expect("preserved"), b"do-not-delete");

        let link = dir.path().join("link.serve.sock");
        std::os::unix::fs::symlink(&reg, &link).expect("symlink");
        assert!(bind_control_socket(&link).is_err());
        assert!(std::fs::symlink_metadata(&link).is_ok());

        let sock = dir.path().join("stale.serve.sock");
        let first = std::os::unix::net::UnixListener::bind(&sock).expect("bind");
        drop(first);
        let rebound = bind_control_socket(&sock).expect("rebind stale");
        drop(rebound);
        let _ = crate::serve_registry::remove_socket_if_socket(&sock);
    }
}
