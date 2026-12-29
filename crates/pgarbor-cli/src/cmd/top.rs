//! `pgarbor top`: zero-dependency ANSI live monitor for a `.pga` database file showing header
//! metadata, live `serve` PID / listeners / `branch_routing` status, the branch tree, and health.
use std::path::Path;
use std::time::Duration;

use pgarbor_branches::{BranchManager, BranchState};
use pgarbor_storage::VerifyLevel;
use serde::Serialize;

use crate::cli::TopArgs;
use crate::cmd::branch::tree;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::reports::ServeInfo;
use crate::style;

#[derive(Debug, Clone, Serialize)]
pub struct TopBranch {
    pub name: String,
    pub id: String,
    pub parent: Option<String>,
    pub is_default: bool,
    pub is_protected: bool,
    pub state: String,
    pub head_seq: u64,
    pub snapshots: usize,
    pub served: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TopSnapshot {
    pub path: String,
    pub timestamp_unix_ms: u64,
    pub file_len: Option<u64>,
    pub format_version: Option<u32>,
    pub page_size: Option<u32>,
    pub commit_seq: Option<u64>,
    pub db_uuid: Option<String>,
    pub default_branch: Option<String>,
    pub active_branches: Option<usize>,
    pub deleted_branches: Option<usize>,
    pub branches: Vec<TopBranch>,
    pub held_by: Option<ServeInfo>,
    pub health: String,
    pub problems: Vec<String>,
}

pub fn run(ctx: &mut Ctx, args: &TopArgs) -> CliResult<Exit> {
    if args.interval_ms == 0 {
        return Err(CliError::usage("--interval-ms must be greater than 0"));
    }
    let is_tty = style::ansi_terminal(style::Stream::Stdout);
    if args.once || !is_tty {
        let (snap, failure) = collect_snapshot(&args.file)?;
        if ctx.json {
            ctx.emit_json(&snap)?;
        } else {
            let unicode = is_tty;
            let frame = render_frame(&snap, ctx.color_out, false, unicode);
            ctx.out_line(&frame);
        }
        return match failure {
            Some(err) => Err(err),
            None => Ok(Exit::OK),
        };
    }

    let _guard = crate::signals::guard()
        .map_err(|e| CliError::io("could not install signal handlers", &e))?;
    let interval = Duration::from_millis(args.interval_ms);
    let clear_screen = !ctx.json && is_tty;
    loop {
        let (snap, _failure) = collect_snapshot(&args.file)?;
        if ctx.json {
            ctx.emit_json_line(&snap)?;
        } else {
            let frame = render_frame(&snap, ctx.color_out, clear_screen, is_tty);
            let _ = writeln!(ctx.out, "{frame}");
            let _ = ctx.out.flush();
        }
        if crate::signals::shutdown_requested() || !crate::signals::pause(interval) {
            return Ok(Exit::OK);
        }
    }
}

fn collect_snapshot(path: &Path) -> CliResult<(TopSnapshot, Option<CliError>)> {
    let mut snap = TopSnapshot {
        path: path.display().to_string(),
        timestamp_unix_ms: crate::humanize::now_unix_ms(),
        file_len: None,
        format_version: None,
        page_size: None,
        commit_seq: None,
        db_uuid: None,
        default_branch: None,
        active_branches: None,
        deleted_branches: None,
        branches: Vec::new(),
        held_by: None,
        health: "ok".to_string(),
        problems: Vec::new(),
    };

    match std::fs::metadata(path) {
        Ok(meta) => snap.file_len = Some(meta.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            snap.health = "error".to_string();
            snap.problems.push("file does not exist".to_string());
            let err = CliError::not_found(format!(
                "database file \"{}\" does not exist",
                path.display()
            ));
            return Ok((snap, Some(err)));
        }
        Err(e) => return Err(CliError::io("could not stat database file", &e)),
    }

    snap.held_by = crate::serve_registry::read_info(path)?;
    let mut failure = None;

    match crate::open::open_container_readonly(path, VerifyLevel::Roots) {
        Ok(container) => {
            let sb = container.superblock();
            snap.db_uuid = Some(container.db_uuid().to_hyphenated());
            snap.format_version = Some(sb.format_version);
            snap.page_size = Some(container.page_size());
            snap.commit_seq = Some(container.commit_seq().0);
            let mgr = BranchManager::new(container);
            let default_id = match mgr.default_branch() {
                Ok(def) => {
                    snap.default_branch = def.as_ref().map(|r| r.name.clone());
                    def.map(|r| r.id)
                }
                Err(e) => {
                    snap.problems.push(e.message.clone());
                    failure = Some(CliError::from(e));
                    None
                }
            };
            match mgr.list(true) {
                Ok(records) => {
                    let id_to_name: std::collections::BTreeMap<_, _> = records
                        .iter()
                        .map(|r| (r.id, r.name.clone()))
                        .collect();
                    let mut active = 0usize;
                    let mut deleted = 0usize;
                    let mut rows = Vec::with_capacity(records.len());
                    for r in &records {
                        let is_deleted = r.state == BranchState::Deleted;
                        if is_deleted {
                            deleted += 1;
                        } else {
                            active += 1;
                        }
                        let id_str = r.id.to_hyphenated();
                        let served = snap.held_by.as_ref().is_some_and(|info| {
                            info.listeners.iter().any(|l| match &l.branch_id {
                                Some(bid) => *bid == id_str,
                                None => l.branch == r.name,
                            })
                        });
                        let is_protected = mgr.is_protected(&r.id).unwrap_or(false);
                        rows.push(TopBranch {
                            name: r.name.clone(),
                            id: id_str,
                            parent: r.parent.and_then(|pid| id_to_name.get(&pid).cloned()),
                            is_default: default_id == Some(r.id),
                            is_protected,
                            state: if is_deleted { "deleted" } else { "active" }.to_string(),
                            head_seq: r.head_seq.0,
                            snapshots: r.snapshots.len(),
                            served,
                        });
                    }
                    snap.active_branches = Some(active);
                    snap.deleted_branches = Some(deleted);
                    snap.branches = rows;
                }
                Err(e) => {
                    snap.problems.push(e.message.clone());
                    if failure.is_none() {
                        failure = Some(CliError::from(e));
                    }
                }
            }
            if !snap.problems.is_empty() {
                snap.health = "error".to_string();
            }
        }
        Err(err) => {
            if err.exit == Exit::LOCKED && snap.held_by.is_some() {
                snap.health = "served".to_string();
            } else {
                snap.health = "error".to_string();
                snap.problems.push(err.message.clone());
                failure = Some(err);
            }
        }
    }

    Ok((snap, failure))
}

/// Render one `pgarbor top` frame, respecting `color`, `clear_screen`, and UTF-8 glyph choice.
pub fn render_frame(
    snap: &TopSnapshot,
    color: bool,
    clear_screen: bool,
    terminal_glyphs: bool,
) -> String {
    let mut out = String::new();
    if clear_screen {
        out.push_str("\x1b[2J\x1b[H");
    }

    let ts = crate::humanize::timestamp(snap.timestamp_unix_ms).unwrap_or_default();
    let title = if ts.is_empty() {
        format!("pgarbor top  {}", snap.path)
    } else {
        format!("pgarbor top  {}  {ts}", snap.path)
    };
    out.push_str(&style::paint(color, style::SGR_BOLD_CYAN, &title));
    out.push('\n');

    let mut meta_parts = Vec::new();
    if let Some(bytes) = snap.file_len {
        meta_parts.push(format!("size {}", format_bytes(bytes)));
    }
    if let Some(ver) = snap.format_version {
        meta_parts.push(format!("format v{ver}"));
    }
    if let Some(page) = snap.page_size {
        meta_parts.push(format!("page {page} B"));
    }
    if let Some(seq) = snap.commit_seq {
        meta_parts.push(format!("commit {seq}"));
    }
    if !meta_parts.is_empty() {
        out.push_str(&meta_parts.join("  |  "));
        out.push('\n');
    }

    // Live serve line + routing badge
    match &snap.held_by {
        Some(info) => {
            let listeners: Vec<String> = info
                .listeners
                .iter()
                .map(|l| format!("{}:{} ({})", l.host, l.port, l.branch))
                .collect();
            let mut badges = Vec::new();
            if info.branch_routing {
                badges.push(style::paint(color, style::SGR_CYAN, "[branch_routing]"));
            }
            if info.auto_branch {
                badges.push(style::paint(color, style::SGR_CYAN, "[auto_branch]"));
            }
            let badge_str = if badges.is_empty() {
                String::new()
            } else {
                format!(" {}", badges.join(" "))
            };
            let listen_str = if listeners.is_empty() {
                "none".to_string()
            } else {
                listeners.join(", ")
            };
            out.push_str(&format!(
                "{} pid {}  listeners: {}{}\n",
                style::paint(color, style::SGR_BOLD, "serve:"),
                info.pid,
                listen_str,
                badge_str
            ));
        }
        None => {
            out.push_str(&format!(
                "{} {}\n",
                style::paint(color, style::SGR_BOLD, "serve:"),
                style::paint(color, style::SGR_DIM, "stopped")
            ));
        }
    }

    // Branch tree
    out.push('\n');
    if !snap.branches.is_empty() {
        let active = snap.active_branches.unwrap_or(0);
        let deleted = snap.deleted_branches.unwrap_or(0);
        out.push_str(&format!(
            "{}\n",
            style::paint(
                color,
                style::SGR_BOLD,
                &format!("branches ({active} active, {deleted} deleted):")
            )
        ));
        let nodes: Vec<tree::Node> = snap
            .branches
            .iter()
            .map(|b| {
                let mut marks = Vec::new();
                if b.is_default {
                    marks.push("*".to_string());
                }
                if b.is_protected {
                    marks.push("[protected]".to_string());
                }
                if b.served {
                    marks.push("[served]".to_string());
                }
                if b.state == "deleted" {
                    marks.push("[deleted]".to_string());
                }
                marks.push(format!("seq={}", b.head_seq));
                tree::Node {
                    name: b.name.clone(),
                    parent: b.parent.clone(),
                    marks: marks.join(" "),
                }
            })
            .collect();
        let glyphs = tree::glyphs_for(terminal_glyphs, tree::locale_from_env().as_deref());
        out.push_str(&tree::render_styled(&nodes, glyphs, color));
        out.push('\n');
    } else if snap.health == "served" {
        out.push_str(&format!(
            "{}\n",
            style::paint(
                color,
                style::SGR_DIM,
                "branches: exclusive lock held by live serve"
            )
        ));
    }

    // Health summary
    out.push('\n');
    let health_value = match snap.health.as_str() {
        "ok" => style::paint(color, style::SGR_OK, "ok"),
        "served" => style::paint(color, style::SGR_CYAN, "served (live)"),
        _ => style::paint(
            color,
            style::SGR_ERROR,
            &format!("error ({})", snap.problems.join("; ")),
        ),
    };
    out.push_str(&format!(
        "{} {health_value}",
        style::paint(color, style::SGR_BOLD, "health:")
    ));
    out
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
    use crate::reports::ListenerInfo;

    fn sample_snapshot() -> TopSnapshot {
        TopSnapshot {
            path: "app.pga".to_string(),
            timestamp_unix_ms: 1_700_000_000_000,
            file_len: Some(65_536),
            format_version: Some(1),
            page_size: Some(8192),
            commit_seq: Some(12),
            db_uuid: Some("uuid".to_string()),
            default_branch: Some("main".to_string()),
            active_branches: Some(2),
            deleted_branches: Some(0),
            branches: vec![
                TopBranch {
                    name: "main".to_string(),
                    id: "1".to_string(),
                    parent: None,
                    is_default: true,
                    is_protected: true,
                    state: "active".to_string(),
                    head_seq: 12,
                    snapshots: 1,
                    served: true,
                },
                TopBranch {
                    name: "feat".to_string(),
                    id: "2".to_string(),
                    parent: Some("main".to_string()),
                    is_default: false,
                    is_protected: false,
                    state: "active".to_string(),
                    head_seq: 15,
                    snapshots: 0,
                    served: false,
                },
            ],
            held_by: Some(ServeInfo {
                format: crate::serve_registry::INFO_FORMAT.to_string(),
                pid: 4242,
                db_path: "app.pga".to_string(),
                db_uuid: "uuid".to_string(),
                started_unix_ms: 1_700_000_000_000,
                listeners: vec![ListenerInfo {
                    branch: "main".to_string(),
                    branch_id: Some("1".to_string()),
                    host: "127.0.0.1".to_string(),
                    port: 5432,
                    socket_dir: None,
                    on_demand: false,
                }],
                control: None,
                branch_routing: true,
                auto_branch: false,
            }),
            health: "ok".to_string(),
            problems: Vec::new(),
        }
    }

    #[test]
    fn plain_frame_has_no_ansi_and_shows_all_sections() {
        let frame = render_frame(&sample_snapshot(), false, false, false);
        assert!(!frame.contains("\x1b["), "{frame:?}");
        assert!(frame.contains("pgarbor top  app.pga"), "{frame}");
        assert!(frame.contains("format v1"), "{frame}");
        assert!(frame.contains("page 8192 B"), "{frame}");
        assert!(frame.contains("commit 12"), "{frame}");
        assert!(frame.contains("pid 4242"), "{frame}");
        assert!(frame.contains("[branch_routing]"), "{frame}");
        assert!(frame.contains("main * [protected] [served] seq=12"), "{frame}");
        assert!(frame.contains("`-- feat seq=15"), "{frame}");
        assert!(frame.contains("health: ok"), "{frame}");
    }

    #[test]
    fn colored_frame_emits_ansi_and_clear_screen() {
        let frame = render_frame(&sample_snapshot(), true, true, false);
        assert!(frame.starts_with("\x1b[2J\x1b[H"), "{frame:?}");
        assert!(frame.contains("\x1b[36m[branch_routing]\x1b[0m"), "{frame:?}");
        assert!(frame.contains("\x1b[32mok\x1b[0m"), "{frame:?}");
    }
}
