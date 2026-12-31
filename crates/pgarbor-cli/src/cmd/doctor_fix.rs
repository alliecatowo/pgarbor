//! Safe repair actions for `pgarbor doctor --fix` (extracted from `doctor.rs`).
use std::fs::{self, OpenOptions};
use std::path::Path;

use pgarbor_branches::BranchManager;
use pgarbor_storage::VerifyLevel;
use serde::Serialize;

use crate::exit::Exit;
use crate::humanize;
use crate::open::{open_container_readonly, open_database, OpenSpec};
use crate::reports::{DoctorCheck, ServeInfo};

use super::leftover_paths;

const COMPACT_BLOAT_THRESHOLD: f64 = 0.25;

#[derive(Debug, Clone, Serialize)]
pub(super) struct DoctorAction {
    pub(super) name: &'static str,
    pub(super) status: &'static str,
    pub(super) message: String,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct DoctorFixOutput {
    pub(super) path: Option<String>,
    pub(super) ok: bool,
    pub(super) checks: Vec<DoctorCheck>,
    pub(super) actions: Vec<DoctorAction>,
}

fn is_file_locked_by_other(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

fn db_is_in_use(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    if matches!(crate::serve_registry::read_info(path), Ok(Some(_))) {
        return true;
    }
    matches!(open_container_readonly(path, VerifyLevel::None), Err(e) if e.exit == Exit::LOCKED)
}

pub(super) fn cleanup_stale_serve_registry(path: &Path, actions: &mut Vec<DoctorAction>) {
    let info_path = crate::serve_registry::info_path(path);
    let sock_path = crate::serve_registry::control_socket_path(path);
    let bytes = match fs::read(&info_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            actions.push(DoctorAction {
                name: "serve_registry",
                status: "skip",
                message: format!("could not read {}: {e}", info_path.display()),
            });
            return;
        }
    };
    let Ok(info) = serde_json::from_slice::<ServeInfo>(&bytes) else {
        actions.push(DoctorAction {
            name: "serve_registry",
            status: "skip",
            message: format!("{} is malformed; leaving untouched", info_path.display()),
        });
        return;
    };
    if info.format != crate::serve_registry::INFO_FORMAT {
        actions.push(DoctorAction {
            name: "serve_registry",
            status: "skip",
            message: format!("{} has unexpected format '{}'; leaving untouched", info_path.display(), info.format),
        });
        return;
    }
    if info.pid == std::process::id() || crate::serve_registry::process_alive(info.pid) {
        actions.push(DoctorAction {
            name: "serve_registry",
            status: "skip",
            message: format!("serve registry belongs to live pid {}; leaving untouched", info.pid),
        });
        return;
    }
    let mut removed = Vec::new();
    match fs::remove_file(&info_path) {
        Ok(()) => removed.push(info_path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            actions.push(DoctorAction {
                name: "serve_registry",
                status: "skip",
                message: format!("could not remove {}: {e}", info_path.display()),
            });
            return;
        }
    }
    match fs::remove_file(&sock_path) {
        Ok(()) => removed.push(sock_path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {}
    }
    if !removed.is_empty() {
        actions.push(DoctorAction {
            name: "serve_registry",
            status: "fixed",
            message: format!("removed stale serve registry metadata for dead pid {}: {}", info.pid, removed.join(", ")),
        });
    }
}

pub(super) fn cleanup_stale_pid_file(path: &Path, actions: &mut Vec<DoctorAction>) {
    let pid_path = crate::pid_file::path(path);
    let text = match fs::read_to_string(&pid_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            actions.push(DoctorAction {
                name: "postmaster_pid",
                status: "skip",
                message: format!("could not read {}: {e}", pid_path.display()),
            });
            return;
        }
    };
    let parsed_pid = text
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<i64>().ok())
        .map(i64::unsigned_abs)
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p != 0);
    let Some(pid) = parsed_pid else {
        actions.push(DoctorAction {
            name: "postmaster_pid",
            status: "skip",
            message: format!("{} has no valid PID; leaving untouched", pid_path.display()),
        });
        return;
    };
    if pid == std::process::id() || crate::serve_registry::process_alive(pid) {
        actions.push(DoctorAction {
            name: "postmaster_pid",
            status: "skip",
            message: format!("{} belongs to live pid {}; leaving untouched", pid_path.display(), pid),
        });
        return;
    }
    match fs::remove_file(&pid_path) {
        Ok(()) => actions.push(DoctorAction {
            name: "postmaster_pid",
            status: "fixed",
            message: format!("removed stale {} for dead pid {pid}", pid_path.display()),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => actions.push(DoctorAction {
            name: "postmaster_pid",
            status: "skip",
            message: format!("could not remove {}: {e}", pid_path.display()),
        }),
    }
}

pub(super) fn cleanup_leftovers(path: &Path, actions: &mut Vec<DoctorAction>) {
    let candidates = leftover_paths(path);
    if candidates.is_empty() {
        return;
    }
    if db_is_in_use(path) {
        actions.push(DoctorAction {
            name: "leftovers",
            status: "skip",
            message: "database is in use; leaving leftover temporary files untouched".to_string(),
        });
        return;
    }
    for candidate in candidates {
        if is_file_locked_by_other(&candidate) {
            actions.push(DoctorAction {
                name: "leftovers",
                status: "skip",
                message: format!("{} is locked by another process; leaving untouched", candidate.display()),
            });
            continue;
        }
        match fs::remove_file(&candidate) {
            Ok(()) => actions.push(DoctorAction {
                name: "leftovers",
                status: "fixed",
                message: format!("removed orphaned temporary file {}", candidate.display()),
            }),
            Err(e) => actions.push(DoctorAction {
                name: "leftovers",
                status: "skip",
                message: format!("could not remove {}: {e}", candidate.display()),
            }),
        }
    }
}

fn maybe_compact(path: &Path, actions: &mut Vec<DoctorAction>) {
    if !path.is_file() {
        return;
    }
    let ratio_opt = match open_container_readonly(path, VerifyLevel::Roots) {
        Ok(container) => BranchManager::new(container).space().ok().map(|(_, s)| {
            let ratio = if s.file_bytes > 0 {
                s.reclaimable_bytes as f64 / s.file_bytes as f64
            } else {
                0.0
            };
            (ratio, s.reclaimable_bytes, s.file_bytes)
        }),
        Err(e) if e.exit == Exit::LOCKED => {
            actions.push(DoctorAction {
                name: "compact",
                status: "skip",
                message: "database is locked; skipping compaction".to_string(),
            });
            return;
        }
        Err(_) => None,
    };
    let Some((ratio, reclaimable, file_bytes)) = ratio_opt else {
        actions.push(DoctorAction {
            name: "compact",
            status: "skip",
            message: "could not inspect database space usage; skipping compaction".to_string(),
        });
        return;
    };
    if reclaimable == 0 || ratio < COMPACT_BLOAT_THRESHOLD {
        actions.push(DoctorAction {
            name: "compact",
            status: "ok",
            message: format!(
                "bloat {:.1}% below {:.0}% threshold ({} reclaimable of {}); compaction not needed",
                ratio * 100.0,
                COMPACT_BLOAT_THRESHOLD * 100.0,
                humanize::bytes(reclaimable).unwrap_or_else(|_| format!("{reclaimable} B")),
                humanize::bytes(file_bytes).unwrap_or_else(|_| format!("{file_bytes} B"))
            ),
        });
        return;
    }
    let db = match open_database(path, &OpenSpec::existing()) {
        Ok(db) => db,
        Err(e) => {
            actions.push(DoctorAction {
                name: "compact",
                status: "skip",
                message: format!("could not open database for compaction: {}", e.message),
            });
            return;
        }
    };
    let compacted = db.compact();
    let _ = db.close();
    match compacted {
        Ok(report) => {
            let saved = report.old_file_len.saturating_sub(report.new_file_len);
            actions.push(DoctorAction {
                name: "compact",
                status: "fixed",
                message: format!(
                    "compacted database: {} -> {} (reclaimed {})",
                    humanize::bytes(report.old_file_len).unwrap_or_else(|_| format!("{} B", report.old_file_len)),
                    humanize::bytes(report.new_file_len).unwrap_or_else(|_| format!("{} B", report.new_file_len)),
                    humanize::bytes(saved).unwrap_or_else(|_| format!("{saved} B"))
                ),
            });
        }
        Err(e) => actions.push(DoctorAction {
            name: "compact",
            status: "skip",
            message: format!("compaction failed: {}", e.message),
        }),
    }
}

pub(super) fn apply_fixes(path: &Path, do_compact: bool) -> Vec<DoctorAction> {
    let mut actions = Vec::new();
    cleanup_stale_serve_registry(path, &mut actions);
    cleanup_stale_pid_file(path, &mut actions);
    cleanup_leftovers(path, &mut actions);
    if do_compact {
        maybe_compact(path, &mut actions);
    }
    actions
}
