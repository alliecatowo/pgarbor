//! Unix socket binding, listener tracking, and connection handling (extracted from `control.rs`).
use std::io::Read;

use crate::ctx::CliError;
use crate::paths::BoundBranch;

use super::{
    error_response, failure_response, listener_records, named, parse_request,
    resolve_listen_branch, success_response, OnDemand, UnixState,
};

pub(super) fn socket_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_socket().then_some((meta.dev(), meta.ino()))
}

pub(super) fn remove_bound_socket(path: &std::path::Path, expected: Option<(u64, u64)>) {
    if let Some(id) = expected
        && socket_identity(path) == Some(id) {
            let _ = crate::serve_registry::remove_socket_if_socket(path);
        }
}

pub(super) fn bind_control_socket(path: &std::path::Path) -> Result<std::os::unix::net::UnixListener, CliError> {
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

fn rewrite_info(info: &std::sync::Arc<std::sync::Mutex<crate::reports::ServeInfo>>, state: &UnixState) {
    let Ok(entries) = state.entries.lock() else { return };
    if let Ok(mut record) = info.lock() {
        record.listeners = listener_records(state, &entries);
        let _ = crate::serve_registry::write_info(&state.cfg.db_path, &record);
    }
}

/// Give the recorded listeners their branches' current names after a rename. It leaves `entries`
/// alone: a forwarded branch command renames while holding it.
pub(super) fn relabel_info(info: &std::sync::Mutex<crate::reports::ServeInfo>, state: &UnixState) {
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

pub(super) fn serve_connection(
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
