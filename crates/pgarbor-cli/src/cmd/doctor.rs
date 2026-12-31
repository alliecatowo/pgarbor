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

use pgarbor_storage::{NoNestedRoots, VerifyLevel};

use crate::cli::DoctorArgs;
use crate::ctx::{CliResult, Ctx};
use crate::exit::Exit;
use crate::open::open_container_readonly;
use crate::reports::{DoctorCheck, DoctorOutput, WalRingMetaJson};

#[path = "doctor_fix.rs"]
mod fix;
use fix::{apply_fixes, DoctorFixOutput};
#[cfg(test)]
use crate::reports::ServeInfo;
#[cfg(test)]
use fix::{cleanup_leftovers, cleanup_stale_pid_file, cleanup_stale_serve_registry};

fn check(name: &str, status: &str, message: impl Into<String>, hint: Option<&str>) -> DoctorCheck {
    DoctorCheck { name: name.to_string(), status: status.to_string(), message: message.into(), hint: hint.map(str::to_string), wal_ring: None }
}

fn wal_ring_suffix(ring_meta: Option<pgarbor_storage::wal::WalRingMeta>) -> String {
    match ring_meta {
        Some(m) => format!(
            " [format={}, epoch={}, capacity={}, head={}]",
            m.format, m.wal_epoch, m.ring_capacity, m.head_offset
        ),
        None => String::new(),
    }
}

fn check_with_wal_ring(
    name: &str,
    status: &str,
    message: impl Into<String>,
    hint: Option<&str>,
    ring_meta: Option<pgarbor_storage::wal::WalRingMeta>,
) -> DoctorCheck {
    DoctorCheck {
        wal_ring: ring_meta.map(WalRingMetaJson::from),
        ..check(name, status, message, hint)
    }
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

pub(super) fn leftover_paths(path: &Path) -> Vec<PathBuf> {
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
            && e.message.contains("un-checkpointed frame") => {
            let ring_meta = crate::open::inspect_wal_ring_meta_readonly(&wal_path);
            check_with_wal_ring(
                "wal",
                "warn",
                format!("micro-WAL \"{}\" present: {}{}", wal_path.display(), e.message, wal_ring_suffix(ring_meta)),
                Some("open the database writable (without --read-only) to replay and checkpoint pending micro-WAL frames"),
                ring_meta,
            )
        }
        Err(e) => check(
            "wal",
            "fail",
            format!("micro-WAL \"{}\" present; could not open container to validate it: {}", wal_path.display(), e.message),
            Some("run pgarbor verify and inspect the database and micro-WAL"),
        ),
        Ok(container) => match crate::open::inspect_wal_sidecar(path, &container) {
            crate::open::WalSidecarStatus::Absent => check("wal", "ok", "no micro-WAL sidecar present", None),
            crate::open::WalSidecarStatus::Clean { wal_path, ring_meta } => check_with_wal_ring(
                "wal",
                "ok",
                format!("micro-WAL \"{}\" is clean (0 un-checkpointed frames){}", wal_path.display(), wal_ring_suffix(ring_meta)),
                None,
                ring_meta,
            ),
            crate::open::WalSidecarStatus::PendingFrames { wal_path, frames, valid_bytes, file_bytes, ring_meta } => check_with_wal_ring(
                "wal",
                "warn",
                format!(
                    "micro-WAL \"{}\" contains {frames} un-checkpointed frame(s) ({valid_bytes} valid of {file_bytes} bytes){}",
                    wal_path.display(),
                    wal_ring_suffix(ring_meta)
                ),
                Some("open the database writable to replay and checkpoint pending micro-WAL frames"),
                ring_meta,
            ),
            crate::open::WalSidecarStatus::TruncatedTail { wal_path, reason, ring_meta } => check_with_wal_ring(
                "wal",
                "warn",
                format!(
                    "micro-WAL \"{}\" has truncated/corrupt tail: {reason}{}",
                    wal_path.display(),
                    wal_ring_suffix(ring_meta)
                ),
                Some("open the database writable to clean up the micro-WAL tail"),
                ring_meta,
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
#[path = "doctor_tests.rs"]
mod tests;
