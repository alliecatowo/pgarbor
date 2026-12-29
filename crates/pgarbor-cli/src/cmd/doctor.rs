//! `pgarbor doctor` (lease CLI-16): explain problems; `--fix` safely cleans stale artifacts.
//!
//! Without `--fix`, runs checks in a stable order and reports repair hints. The database is always
//! opened read-only; the only filesystem write is a temporary probe in its parent directory.
//! With `--fix`, safely removes unlocked orphaned `.compact-tmp`/`.export-tmp`/`.detach-tmp` files,
//! cleans stale `postmaster.pid` and serve registry metadata belonging to dead PIDs, and optionally
//! compacts the database when `--compact` is passed and bloat warrants it.
use std::fs::{self, OpenOptions};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use pgarbor_branches::BranchManager;
use pgarbor_storage::{NoNestedRoots, VerifyLevel};
use serde::Serialize;

use crate::cli::DoctorArgs;
use crate::ctx::{CliResult, Ctx};
use crate::exit::Exit;
use crate::humanize;
use crate::open::{open_container_readonly, open_database, OpenSpec};
use crate::reports::{DoctorCheck, DoctorOutput, ServeInfo};

const COMPACT_BLOAT_THRESHOLD: f64 = 0.25;

#[derive(Debug, Clone, Serialize)]
struct DoctorAction {
    name: &'static str,
    status: &'static str,
    message: String,
}

#[derive(Debug, Clone, Serialize)]
struct DoctorFixOutput {
    path: Option<String>,
    ok: bool,
    checks: Vec<DoctorCheck>,
    actions: Vec<DoctorAction>,
}

fn check(name: &str, status: &str, message: impl Into<String>, hint: Option<&str>) -> DoctorCheck {
    DoctorCheck { name: name.to_string(), status: status.to_string(), message: message.into(), hint: hint.map(str::to_string) }
}

fn file_check(path: &Path) -> DoctorCheck {
    match fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => check("file", "fail", format!("file does not exist: {}", path.display()), Some("check the database path or create it with pgarbor init")),
        Err(e) => check("file", "fail", format!("could not inspect file: {e}"), Some("check file permissions and the path")),
        Ok(m) if !m.is_file() => check("file", "fail", "path is not a regular file", Some("pass the path to a PGArbor database file")),
        Ok(m) => {
            if let Err(e) = OpenOptions::new().read(true).open(path) {
                return check("file", "fail", format!("file is not readable: {e}"), Some("check file permissions"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if m.permissions().mode() & 0o222 == 0 {
                    return check("file", "warn", "file is read-only; serve --read-only only", Some("make the file writable before running a writable server"));
                }
            }
            check("file", "ok", "file exists and is readable", None)
        }
    }
}

fn directory_check(path: &Path) -> DoctorCheck {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let name = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("database"));
    let mut probe_name = name.to_os_string();
    probe_name.push(".doctor-probe");
    let probe = parent.join(probe_name);
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            match fs::remove_file(&probe) {
                Ok(()) => check("directory", "ok", "parent directory is writable", None),
                Err(e) => check("directory", "warn", format!("could not remove directory probe: {e}"), Some("remove the doctor probe file after checking directory permissions")),
            }
        }
        Err(e) => check("directory", "warn", format!("parent directory is not writable: {e}"), Some("check parent directory permissions; writable access is needed for compact/export/serve metadata")),
    }
}

fn leftover_paths(path: &Path) -> Vec<PathBuf> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let base = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("database")).to_string_lossy();
    let mut found = Vec::new();
    for suffix in [".compact-tmp", ".export-tmp"] {
        let candidate = parent.join(format!("{base}{suffix}"));
        if candidate.exists() {
            found.push(candidate);
        }
    }
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".detach-tmp") {
                found.push(entry.path());
            }
        }
    }
    found
}

fn leftovers_check(path: &Path) -> DoctorCheck {
    let found: Vec<String> = leftover_paths(path).into_iter().map(|p| p.display().to_string()).collect();
    if found.is_empty() { check("leftovers", "ok", "no interrupted-operation files found", None) }
    else { check("leftovers", "warn", format!("leftover temporary files: {}", found.join(", ")), Some("left over from an interrupted compact/export; run pgarbor doctor --fix to clean when unlocked")) }
}

fn is_file_locked_by_other(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
            return false;
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN);
        }
        unsafe {
            let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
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

fn cleanup_stale_serve_registry(path: &Path, actions: &mut Vec<DoctorAction>) {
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

fn cleanup_stale_pid_file(path: &Path, actions: &mut Vec<DoctorAction>) {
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

fn cleanup_leftovers(path: &Path, actions: &mut Vec<DoctorAction>) {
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

fn apply_fixes(path: &Path, do_compact: bool) -> Vec<DoctorAction> {
    let mut actions = Vec::new();
    cleanup_stale_serve_registry(path, &mut actions);
    cleanup_stale_pid_file(path, &mut actions);
    cleanup_leftovers(path, &mut actions);
    if do_compact {
        maybe_compact(path, &mut actions);
    }
    actions
}

fn wal_check(path: &Path) -> DoctorCheck {
    let wal_path = pgarbor_storage::wal::wal_path_for(path);
    match fs::symlink_metadata(&wal_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return check("wal", "ok", "no micro-WAL sidecar present", None);
        }
        Err(e) => {
            return check(
                "wal",
                "fail",
                format!("could not inspect micro-WAL \"{}\": {e}", wal_path.display()),
                Some("check file permissions for the micro-WAL sidecar"),
            );
        }
        Ok(m) if !m.is_file() => {
            return check(
                "wal",
                "fail",
                format!("micro-WAL path \"{}\" is not a regular file", wal_path.display()),
                Some("remove or replace the invalid micro-WAL path before opening the database"),
            );
        }
        Ok(_) => {}
    }
    match open_container_readonly(path, VerifyLevel::None) {
        Err(e) if e.exit == Exit::LOCKED => check(
            "wal",
            "skip",
            format!("micro-WAL \"{}\" present; skipped validation while database is locked", wal_path.display()),
            Some("stop the process holding the database lock before inspecting the micro-WAL"),
        ),
        Err(e) if e.sqlstate.as_deref() == Some(pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE.code())
            && e.message.contains("un-checkpointed frame") => check(
            "wal",
            "warn",
            format!("micro-WAL \"{}\" present: {}", wal_path.display(), e.message),
            Some("open the database writable (without --read-only) to replay and checkpoint pending micro-WAL frames"),
        ),
        Err(e) => check(
            "wal",
            "fail",
            format!("micro-WAL \"{}\" present; could not open container to validate it: {}", wal_path.display(), e.message),
            Some("run pgarbor verify and inspect the database and micro-WAL"),
        ),
        Ok(container) => match crate::open::inspect_wal_sidecar(path, &container) {
            crate::open::WalSidecarStatus::Absent => check("wal", "ok", "no micro-WAL sidecar present", None),
            crate::open::WalSidecarStatus::Clean { wal_path } => check(
                "wal",
                "ok",
                format!("micro-WAL \"{}\" is clean (0 un-checkpointed frames)", wal_path.display()),
                None,
            ),
            crate::open::WalSidecarStatus::PendingFrames { wal_path, frames, valid_bytes, file_bytes } => check(
                "wal",
                "warn",
                format!(
                    "micro-WAL \"{}\" contains {frames} un-checkpointed frame(s) ({valid_bytes} valid of {file_bytes} bytes)",
                    wal_path.display()
                ),
                Some("open the database writable to replay and checkpoint pending micro-WAL frames"),
            ),
            crate::open::WalSidecarStatus::TruncatedTail { wal_path, reason } => check(
                "wal",
                "warn",
                format!("micro-WAL \"{}\" has truncated/corrupt tail: {reason}", wal_path.display()),
                Some("open the database writable to clean up the micro-WAL tail"),
            ),
            crate::open::WalSidecarStatus::Error { wal_path, message } => check(
                "wal",
                "fail",
                format!("micro-WAL \"{}\" could not be validated: {message}", wal_path.display()),
                Some("do not open read-only until the micro-WAL is inspected or recovered"),
            ),
        },
    }
}

fn superblock_check(path: &Path) -> DoctorCheck {
    match open_container_readonly(path, VerifyLevel::Roots) {
        Err(e) => {
            let msg = e.message.clone();
            if e.exit == Exit::LOCKED {
                return check("superblock", "skip", "could not read superblock while database is locked", Some("stop the process holding the database lock before inspecting the file"));
            }
            check("superblock", "fail", msg, Some("check the file format; upgrade pgarbor if the format is newer"))
        }
        Ok(container) => {
            let rec = container.recovery_report();
            let mut notes = vec![format!("valid superblock in slot {}", rec.chosen_slot)];
            if rec.fell_back_to_older_slot { notes.push("recovered using the older valid superblock slot".to_string()); }
            if rec.truncated_tail_bytes > 0 { notes.push("uncommitted tail will be truncated on next writable open".to_string()); }
            let warn = rec.fell_back_to_older_slot || rec.truncated_tail_bytes > 0;
            check("superblock", if warn { "warn" } else { "ok" }, notes.join("; "), if warn { Some("make a writable open to complete recovery after ensuring the database is not in use") } else { None })
        }
    }
}

fn integrity_check(path: &Path) -> DoctorCheck {
    match open_container_readonly(path, VerifyLevel::None) {
        Err(e) if e.exit == Exit::LOCKED => check("integrity", "skip", "integrity check skipped because the database is locked", Some("stop the process holding the database lock before verifying")),
        Err(e) => check("integrity", "fail", e.message, Some("run pgarbor verify and restore from a known-good copy if needed")),
        Ok(container) => match container.verify(&NoNestedRoots, VerifyLevel::Full) {
            Err(e) => check("integrity", "fail", e.into_inner().message, Some("run pgarbor verify and restore from a known-good copy if needed")),
            Ok(report) if report.is_ok() => check("integrity", "ok", format!("verified {} pages; {} reachable", report.pages_checked, report.reachable_pages), None),
            Ok(report) => {
                let first = report.errors().next().map(|i| i.message.clone()).unwrap_or_else(|| "integrity verification found errors".to_string());
                check("integrity", "fail", first, Some("restore from a known-good copy; do not write to this database"))
            }
        }
    }
}

fn lock_check(path: &Path) -> DoctorCheck {
    match crate::serve_registry::read_info(path) {
        Ok(Some(info)) => {
            let listener = info.listeners.first().map(|l| format!("{}:{}", l.host, l.port)).unwrap_or_else(|| "unknown address".to_string());
            check("lock", "ok", format!("served by pgarbor pid {} on {listener}", info.pid), None)
        }
        _ => match open_container_readonly(path, VerifyLevel::None) {
            Ok(_) => check("lock", "ok", "database is not locked by another process", None),
            Err(e) if e.exit == Exit::LOCKED => check("lock", "warn", "locked by another process (not a pgarbor serve we can see)", Some("stop the process holding the database lock, or use pgarbor branch exec")),
            Err(e) => check("lock", "skip", format!("lock state unavailable: {}", e.message), Some("resolve file access errors before checking the lock")),
        }
    }
}

fn listener_check(path: &Path) -> DoctorCheck {
    let info = match crate::serve_registry::read_info(path) {
        Ok(Some(i)) => i,
        _ => return check("listener", "skip", "no live serve registry", Some("start pgarbor serve to check listener connectivity")),
    };
    for listener in &info.listeners {
        let addr = format!("{}:{}", listener.host, listener.port);
        let resolved = addr.to_socket_addrs().ok().and_then(|mut a| a.next());
        let connected = resolved.and_then(|a: SocketAddr| TcpStream::connect_timeout(&a, Duration::from_millis(500)).ok());
        if connected.is_none() {
            return check("listener", "fail", format!("listener {} does not accept connections", addr), Some("check whether the server is running and the listener address is reachable"));
        }
    }
    check("listener", "ok", format!("{} listener(s) accept connections", info.listeners.len()), None)
}

fn environment_check() -> DoctorCheck {
    let mut messages = Vec::new();
    let mut warn = false;
    if let Some(db) = std::env::var_os("PGARBOR_DB") {
        let p = PathBuf::from(db);
        if !p.is_file() { messages.push("PGARBOR_DB points to a missing file".to_string()); warn = true; }
    }
    if std::env::var_os("DATABASE_URL").is_some() { messages.push("DATABASE_URL is set; branch exec will refuse without --force-env".to_string()); }
    if messages.is_empty() { check("environment", "ok", "no relevant environment issues", None) }
    else { check("environment", if warn { "warn" } else { "ok" }, messages.join("; "), if warn { Some("correct or unset PGARBOR_DB") } else { None }) }
}

fn filesystem_check() -> DoctorCheck {
    check("filesystem", "skip", "reflink probe unavailable", Some("reflink availability is not exposed as a non-mutating probe"))
}

pub fn run(ctx: &mut Ctx, args: &DoctorArgs) -> CliResult<Exit> {
    let path = args.file.as_ref().or(args.db.db.as_ref()).map(|p| p.as_path());
    let actions = if args.fix {
        path.map(|p| apply_fixes(p, args.compact)).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut checks = Vec::new();
    let mut corrupt = false;
    if let Some(path) = path {
        checks.push(file_check(path));
        if path.is_file() {
            checks.push(directory_check(path));
            checks.push(leftovers_check(path));
            let wal = wal_check(path); corrupt |= wal.status == "fail"; checks.push(wal);
            let sb = superblock_check(path); corrupt |= sb.status == "fail"; checks.push(sb);
            let integrity = integrity_check(path); corrupt |= integrity.status == "fail"; checks.push(integrity);
            checks.push(lock_check(path));
            checks.push(listener_check(path));
        } else {
            for name in ["directory", "leftovers", "wal", "superblock", "integrity", "lock", "listener"] {
                checks.push(check(name, "skip", "database path is not an existing regular file", Some("provide an existing database file")));
            }
        }
        checks.push(environment_check());
        checks.push(filesystem_check());
    } else {
        checks.push(check("file", "fail", "no database path specified", Some("provide FILE or set --db / PGARBOR_DB")));
        checks.push(environment_check());
    }
    let lock_only = checks.iter().any(|c| c.name == "lock" && c.status == "warn")
        && !checks.iter().any(|c| c.status == "fail");
    let ok = !checks.iter().any(|c| c.status == "fail") && !lock_only;
    let exit = if corrupt { Exit::CORRUPT } else if lock_only { Exit::LOCKED }
        else if ok { Exit::OK } else { Exit::FAILURE };
    if ctx.json {
        if args.fix {
            let output = DoctorFixOutput {
                path: path.map(|p| p.display().to_string()),
                ok,
                checks,
                actions,
            };
            ctx.emit_json(&output)?;
        } else {
            let output = DoctorOutput { path: path.map(|p| p.display().to_string()), ok, checks };
            ctx.emit_json(&output)?;
        }
    } else {
        for c in &checks {
            for line in format_check_lines(c, ctx.color_out) {
                ctx.out_line(&line);
            }
        }
        if args.fix {
            if actions.is_empty() {
                ctx.out_line("[ok] fix: nothing to repair");
            } else {
                for a in &actions {
                    ctx.out_line(&format!("[{}] fix {}: {}", a.status, a.name, a.message));
                }
            }
        }
    }
    Ok(exit)
}

fn format_check_lines(c: &DoctorCheck, color: bool) -> Vec<String> {
    let (label, sgr) = match c.status.as_str() {
        "ok" => ("ok", crate::style::SGR_OK),
        "warn" => ("warn", crate::style::SGR_CHANGED),
        "fail" => ("FAIL", crate::style::SGR_REMOVED),
        _ => ("skip", crate::style::SGR_DIM),
    };
    let styled_label = crate::style::paint(color, sgr, label);
    let mut lines = vec![format!("[{styled_label}] {}: {}", c.name, c.message)];
    if let Some(hint) = &c.hint {
        let hint_label = crate::style::paint(color, crate::style::SGR_HINT, "hint");
        lines.push(format!("  {hint_label}: {hint}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir() -> PathBuf {
        // The clock is too coarse to separate parallel tests; the counter does that.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!("pgarbor-doctor-{}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0),
            NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&path).expect("create isolated test directory");
        path
    }

    #[test]
    fn leftover_compact_file_is_warning() {
        let dir = temp_dir();
        let db = dir.join("sample.pga");
        fs::write(dir.join("sample.pga.compact-tmp"), b"interrupted").expect("write fixture");
        let result = leftovers_check(&db);
        assert_eq!(result.status, "warn");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn garbage_file_is_reported_as_corrupt() {
        let dir = temp_dir();
        let db = dir.join("garbage.pga");
        fs::write(&db, b"not a PGArbor file").expect("write fixture");
        let result = superblock_check(&db);
        assert_eq!(result.status, "fail");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn format_check_lines_colors_statuses_only_when_enabled() {
        assert_eq!(format_check_lines(&check("file", "ok", "fine", None), false), vec!["[ok] file: fine"]);
        assert_eq!(format_check_lines(&check("file", "ok", "fine", None), true), vec!["[\x1b[32mok\x1b[0m] file: fine"]);
        assert_eq!(format_check_lines(&check("dir", "warn", "ro", Some("chmod")), true), vec!["[\x1b[33mwarn\x1b[0m] dir: ro", "  \x1b[01;36mhint\x1b[0m: chmod"]);
        assert_eq!(format_check_lines(&check("sb", "fail", "bad", None), true), vec!["[\x1b[31mFAIL\x1b[0m] sb: bad"]);
        assert_eq!(format_check_lines(&check("fs", "skip", "n/a", None), true), vec!["[\x1b[2mskip\x1b[0m] fs: n/a"]);
        assert_eq!(format_check_lines(&check("dir", "warn", "ro", Some("chmod")), false), vec!["[warn] dir: ro", "  hint: chmod"]);
    }

    #[test]
    fn fix_cleans_unlocked_leftovers_and_skips_locked_files() {
        let dir = temp_dir();
        let db = dir.join("fix.pga");
        fs::write(&db, b"not-opened").expect("write db");
        let compact_tmp = dir.join("fix.pga.compact-tmp");
        let export_tmp = dir.join("fix.pga.export-tmp");
        fs::write(&compact_tmp, b"tmp1").expect("write compact-tmp");
        fs::write(&export_tmp, b"tmp2").expect("write export-tmp");

        let mut actions = Vec::new();
        cleanup_leftovers(&db, &mut actions);
        assert!(!compact_tmp.exists());
        assert!(!export_tmp.exists());
        assert_eq!(actions.iter().filter(|a| a.status == "fixed").count(), 2);

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let locked_tmp = dir.join("fix.pga.compact-tmp");
            fs::write(&locked_tmp, b"active").expect("write active tmp");
            let file = OpenOptions::new().read(true).write(true).open(&locked_tmp).expect("open tmp");
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(rc, 0, "flock failed");
            let mut actions2 = Vec::new();
            cleanup_leftovers(&db, &mut actions2);
            assert!(locked_tmp.exists(), "locked temp file must not be deleted");
            assert!(actions2.iter().any(|a| a.status == "skip"));
            drop(file);
        }

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fix_cleans_dead_pid_registry_and_pid_file_but_keeps_live() {
        let dir = temp_dir();
        let db = dir.join("reg.pga");
        fs::write(&db, b"").expect("write db");
        let dead_pid = u32::MAX - 1;

        let dead_info = ServeInfo {
            format: crate::serve_registry::INFO_FORMAT.to_string(),
            pid: dead_pid,
            db_path: fs::canonicalize(&db).expect("canon").display().to_string(),
            db_uuid: "u".to_string(),
            started_unix_ms: 1,
            listeners: Vec::new(),
            control: None,
            branch_routing: false,
            auto_branch: false,
        };
        crate::serve_registry::write_info(&db, &dead_info).expect("write dead serve info");
        let pid_path = crate::pid_file::path(&db);
        fs::write(&pid_path, format!("{dead_pid}\n")).expect("write dead pid");

        let mut actions = Vec::new();
        cleanup_stale_serve_registry(&db, &mut actions);
        cleanup_stale_pid_file(&db, &mut actions);
        assert!(!crate::serve_registry::info_path(&db).exists());
        assert!(!pid_path.exists());
        assert_eq!(actions.iter().filter(|a| a.status == "fixed").count(), 2);

        // Live PID must never be removed.
        let live_info = ServeInfo { pid: std::process::id(), ..dead_info };
        crate::serve_registry::write_info(&db, &live_info).expect("write live serve info");
        fs::write(&pid_path, format!("{}\n", std::process::id())).expect("write live pid");
        let mut live_actions = Vec::new();
        cleanup_stale_serve_registry(&db, &mut live_actions);
        cleanup_stale_pid_file(&db, &mut live_actions);
        assert!(crate::serve_registry::info_path(&db).exists());
        assert!(pid_path.exists());
        assert!(live_actions.iter().all(|a| a.status == "skip"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn wal_check_reports_absent_clean_pending_and_corrupt_sidecars() {
        use pgarbor_storage::wal::{wal_path_for, MicroWal, WalCommitFrame, WalHeader};
        use pgarbor_storage::{OsVfs, SyncMode};
        use std::sync::Arc;

        let dir = temp_dir();
        let db_path = dir.join("wal.pga");
        let db = pgarbor::Database::open_or_create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        db.close().expect("close db");
        drop(db);

        // Absent
        let absent = wal_check(&db_path);
        assert_eq!(absent.status, "ok", "{absent:?}");
        assert!(absent.message.contains("no micro-WAL"));

        let container = open_container_readonly(&db_path, VerifyLevel::Roots).expect("open ro");
        let sb = container.superblock();
        drop(container);
        let wal_path = wal_path_for(&db_path);

        // Clean (0 frames)
        let hdr = WalHeader {
            db_uuid: sb.db_uuid,
            page_size: sb.page_size,
            base_commit_seq: sb.commit_seq,
            base_page_generation: 0,
        };
        let mut wal = MicroWal::create(Arc::new(OsVfs), &wal_path, hdr, SyncMode::Off).expect("create wal");
        let clean = wal_check(&db_path);
        assert_eq!(clean.status, "ok", "{clean:?}");
        assert!(clean.message.contains("clean"));

        // Pending frame
        let frame = WalCommitFrame {
            commit_seq: pgarbor_common::CommitSeq(sb.commit_seq.0 + 1),
            directory_root: sb.directory_root,
            page_count: sb.page_count,
            feature_flags: sb.feature_flags,
            pages: Vec::new(),
        };
        wal.append_commit(&frame).expect("append frame");
        drop(wal);
        let pending = wal_check(&db_path);
        assert_eq!(pending.status, "warn", "{pending:?}");
        assert!(pending.message.contains("1 un-checkpointed frame"));

        // Corrupt
        fs::write(&wal_path, b"corrupt-wal").expect("write corrupt wal");
        let corrupt = wal_check(&db_path);
        assert_eq!(corrupt.status, "fail", "{corrupt:?}");

        let _ = fs::remove_dir_all(dir);
    }
}
