//! `pgarbor status` (lease CLI-12): one-screen summary that works on files the SQL layer cannot open.
//!
//! 1. `resolve_db(file, db)`. `StatusReport.exists/file_len` from `std::fs::metadata`. Missing ->
//!    report with `exists = false`, `readable = false`, problem `file does not exist`, exit 5.
//! 2. `serve_registry::read_info(path)` -> `held_by` (a live `pgarbor serve`).
//! 3. `open::open_container_readonly(path, VerifyLevel::Roots)` (shared lock). Success -> fill
//!    `db_uuid`, `format_version`, `page_size`, `commit_seq` from `Container::superblock()` /
//!    accessors; `pgarbor_branches::BranchManager::new(container)` then `list(true)` ->
//!    `branches` (active), `deleted_branches`, `default_branch` (`default_branch()` name).
//!    Failure: `readable = false` and a problem string with the error message; exit code from
//!    `exit::classify` (3 corrupt, 4 locked: when `held_by` is `Some` a locked file is NOT a
//!    problem - say `served by pgarbor pid N`), report still printed.
//! 4. Human output (stdout), aligned `key: value` lines. `--json` emits `StatusReport`.
use std::path::Path;
use std::time::Duration;

use pgarbor_branches::{BranchManager, BranchState};
use pgarbor_storage::VerifyLevel;

use crate::cli::StatusArgs;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::reports::StatusReport;
use crate::style;

pub fn run(ctx: &mut Ctx, args: &StatusArgs) -> CliResult<Exit> {
    let path = crate::paths::resolve_db(args.file.file.as_deref(), args.file.db.db.as_deref())?;
    if let Some(seconds) = args.watch {
        let interval = crate::cmd::shell_tools::watch_interval(seconds).map_err(CliError::usage)?;
        return run_watch(ctx, &path, interval);
    }
    let (report, failure) = collect_status(&path)?;
    emit_report(ctx, &report)?;
    match failure {
        Some(error) => Err(error),
        None => Ok(Exit::OK),
    }
}

fn collect_status(path: &Path) -> CliResult<(StatusReport, Option<CliError>)> {
    let path_text = path.to_string_lossy().into_owned();
    let mut report = StatusReport {
        path: path_text,
        exists: false,
        file_len: None,
        readable: false,
        db_uuid: None,
        format_version: None,
        page_size: None,
        commit_seq: None,
        default_branch: None,
        branches: None,
        deleted_branches: None,
        held_by: None,
        problems: Vec::new(),
    };

    match std::fs::metadata(path) {
        Ok(metadata) => {
            report.exists = true;
            report.file_len = Some(metadata.len());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            report.problems.push("file does not exist".to_string());
            let err = CliError::not_found(format!("database file \"{}\" does not exist", path.display()));
            return Ok((report, Some(err)));
        }
        Err(error) => return Err(CliError::io("could not stat database file", &error)),
    }

    report.held_by = crate::serve_registry::read_info(path)?;
    let mut failure = None;
    match crate::open::open_container_readonly(path, VerifyLevel::Roots) {
        Ok(container) => {
            let sb = container.superblock();
            report.db_uuid = Some(container.db_uuid().to_hyphenated());
            report.format_version = Some(sb.format_version);
            report.page_size = Some(container.page_size());
            report.commit_seq = Some(container.commit_seq().0);
            let manager = BranchManager::new(container);
            match manager.list(true) {
                Ok(branches) => {
                    let mut active = 0;
                    let mut deleted = 0;
                    for branch in &branches {
                        match branch.state {
                            BranchState::Active => active += 1,
                            BranchState::Deleted => deleted += 1,
                        }
                    }
                    report.branches = Some(active);
                    report.deleted_branches = Some(deleted);
                }
                Err(error) => {
                    failure = Some(CliError::from(error.clone()));
                    report.problems.push(error.into_inner().message);
                }
            }
            if failure.is_none() {
                match manager.default_branch() {
                    Ok(branch) => report.default_branch = branch.map(|record| record.name),
                    Err(error) => {
                        failure = Some(CliError::from(error.clone()));
                        report.problems.push(error.into_inner().message);
                    }
                }
            }
            if failure.is_none() {
                report.readable = true;
            }
        }
        Err(error) => {
            let locked_and_served = error.exit == Exit::LOCKED && report.held_by.is_some();
            if locked_and_served {
                report.readable = true;
            } else {
                report.problems.push(error.message.clone());
                failure = Some(error);
            }
        }
    }

    Ok((report, failure))
}

fn run_watch(ctx: &mut Ctx, path: &Path, interval: Duration) -> CliResult<Exit> {
    let _guard = crate::signals::guard().map_err(|e| CliError::io("could not install signal handlers", &e))?;
    let clear_screen = !ctx.json && style::ansi_terminal(style::Stream::Stdout);
    loop {
        let (report, _failure) = collect_status(path)?;
        if ctx.json {
            ctx.emit_json_line(&report)?;
        } else {
            let ts = crate::humanize::timestamp(crate::humanize::now_unix_ms())
                .unwrap_or_default();
            let frame = format_watch_frame(&report, ctx.color_out, clear_screen, interval, &ts);
            let _ = writeln!(ctx.out, "{frame}");
            let _ = ctx.out.flush();
        }
        if crate::signals::shutdown_requested() || !crate::signals::pause(interval) {
            return Ok(Exit::OK);
        }
    }
}

fn emit_report(ctx: &mut Ctx, report: &StatusReport) -> CliResult<()> {
    if ctx.json {
        ctx.emit_json(report)
    } else {
        ctx.out_line(&format_status_styled(report, ctx.color_out));
        Ok(())
    }
}

#[cfg(test)]
fn format_status(report: &StatusReport) -> String {
    format_status_styled(report, false)
}

/// Format a status report, applying semantic ANSI colors only when `color` is true.
pub fn format_status_styled(report: &StatusReport, color: bool) -> String {
    let mut lines: Vec<(&str, String)> = Vec::new();
    let file_value = match report.file_len {
        Some(bytes) => format!("{} ({})", report.path, format_bytes(bytes)),
        None => report.path.clone(),
    };
    lines.push(("file", file_value));
    if let Some(id) = &report.db_uuid {
        lines.push(("id", id.clone()));
    }
    if let (Some(version), Some(page_size), Some(commit)) =
        (report.format_version, report.page_size, report.commit_seq)
    {
        lines.push(("format", format!("{version} (page size {page_size}, commit {commit})")));
    }
    if let (Some(active), Some(deleted)) = (report.branches, report.deleted_branches) {
        let default = report
            .default_branch
            .as_deref()
            .map(|name| format!(" (default: {})", style::paint(color, style::SGR_BOLD_CYAN, name)))
            .unwrap_or_default();
        lines.push(("branches", format!("{active} active, {deleted} deleted{default}")));
    }
    if let Some(info) = &report.held_by {
        let endpoint = info.listeners.first().map(|listener| {
            format!(" on {}:{} (branch {})", listener.host, listener.port, listener.branch)
        }).unwrap_or_default();
        let value = style::paint(color, style::SGR_CYAN, &format!("pgarbor pid {}{}", info.pid, endpoint));
        lines.push(("served by", value));
    }
    let problems = if report.problems.is_empty() {
        style::paint(color, style::SGR_OK, "none")
    } else {
        style::paint(color, style::SGR_REMOVED, &report.problems.join("; "))
    };
    lines.push(("problems", problems));

    let width = lines.iter().map(|(key, _)| key.chars().count()).max().unwrap_or(0);
    lines
        .into_iter()
        .map(|(key, value)| {
            let label = format!("{key}:");
            let pad = " ".repeat((width + 3).saturating_sub(label.chars().count()));
            format!("{}{pad}{value}", style::paint(color, style::SGR_BOLD, &label))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render a single `--watch` frame, optionally clearing an ANSI terminal first.
pub fn format_watch_frame(
    report: &StatusReport,
    color: bool,
    clear_screen: bool,
    interval: Duration,
    timestamp: &str,
) -> String {
    let prefix = if clear_screen { "\x1b[2J\x1b[H" } else { "" };
    let header_text = if timestamp.is_empty() {
        format!("pgarbor status (every {}s)", interval.as_secs_f64())
    } else {
        format!("pgarbor status (every {}s)  {timestamp}", interval.as_secs_f64())
    };
    let header = style::paint(color, style::SGR_DIM, &header_text);
    format!("{prefix}{header}\n\n{}", format_status_styled(report, color))
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    crate::humanize::bytes(bytes).unwrap_or_else(|_| format!("{bytes} B"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank_report(path: &str) -> StatusReport {
        StatusReport {
            path: path.to_string(), exists: false, file_len: None, readable: false,
            db_uuid: None, format_version: None, page_size: None, commit_seq: None,
            default_branch: None, branches: None, deleted_branches: None, held_by: None,
            problems: vec!["file does not exist".to_string()],
        }
    }

    #[test]
    fn formats_missing_file() {
        assert_eq!(format_status(&blank_report("dev.pga")), "file:      dev.pga\nproblems:  file does not exist");
    }

    #[test]
    fn formats_healthy_file() {
        let mut report = blank_report("dev.pga");
        report.exists = true;
        report.readable = true;
        report.file_len = Some(1_258_291);
        report.db_uuid = Some("6f1c0000-0000-0000-0000-000000000000".to_string());
        report.format_version = Some(1);
        report.page_size = Some(8192);
        report.commit_seq = Some(42);
        report.branches = Some(3);
        report.deleted_branches = Some(1);
        report.default_branch = Some("main".to_string());
        report.problems.clear();
        assert_eq!(format_status(&report), "file:      dev.pga (1.2 MiB)\nid:        6f1c0000-0000-0000-0000-000000000000\nformat:    1 (page size 8192, commit 42)\nbranches:  3 active, 1 deleted (default: main)\nproblems:  none");
    }

    #[test]
    fn formats_styled_status_and_watch_frame() {
        let mut report = blank_report("dev.pga");
        report.exists = true;
        report.readable = true;
        report.branches = Some(2);
        report.deleted_branches = Some(0);
        report.default_branch = Some("main".to_string());
        report.held_by = Some(crate::reports::ServeInfo {
            format: crate::serve_registry::INFO_FORMAT.to_string(),
            pid: 4242,
            db_path: "dev.pga".to_string(),
            db_uuid: "uuid".to_string(),
            started_unix_ms: 0,
            listeners: vec![crate::reports::ListenerInfo {
                branch: "main".to_string(),
                branch_id: None,
                host: "127.0.0.1".to_string(),
                port: 5432,
                socket_dir: None,
                on_demand: false,
            }],
            control: None,
            branch_routing: false,
            auto_branch: false,
        });
        report.problems.clear();

        assert_eq!(format_status_styled(&report, false), format_status(&report));
        let styled = format_status_styled(&report, true);
        assert!(styled.contains("\x1b[1mfile:\x1b[0m"), "{styled:?}");
        assert!(styled.contains("\x1b[01;36mmain\x1b[0m"), "{styled:?}");
        assert!(styled.contains("\x1b[36mpgarbor pid 4242 on 127.0.0.1:5432 (branch main)\x1b[0m"), "{styled:?}");
        assert!(styled.contains("\x1b[32mnone\x1b[0m"), "{styled:?}");

        let err_styled = format_status_styled(&blank_report("missing.pga"), true);
        assert!(err_styled.contains("\x1b[31mfile does not exist\x1b[0m"), "{err_styled:?}");

        let frame_tty = format_watch_frame(&report, true, true, Duration::from_secs(2), "2026-12-28 16:00:00");
        assert!(frame_tty.starts_with("\x1b[2J\x1b[H\x1b[2mpgarbor status (every 2s)  2026-12-28 16:00:00\x1b[0m\n\n"), "{frame_tty:?}");
        let frame_plain = format_watch_frame(&report, false, false, Duration::from_secs(5), "2026-12-28 16:00:00");
        assert!(frame_plain.starts_with("pgarbor status (every 5s)  2026-12-28 16:00:00\n\nfile:"), "{frame_plain:?}");
        assert!(!frame_plain.contains("\x1b["), "{frame_plain:?}");
    }
}
