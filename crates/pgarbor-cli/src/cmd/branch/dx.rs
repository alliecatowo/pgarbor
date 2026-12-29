//! Branch DX helpers for B2-B5: protection, `--at` create/reset with undo branch, expiry sweep,
//! `--no-statistics` export, pinning warnings, and markdown review formatting.
use pgarbor::Database;
use pgarbor_branches::compare::CompareReport;
use pgarbor_branches::options::{AtTarget, BranchRef, DetachOptions, DetachStrategy};
use pgarbor_common::BranchId;

use crate::cli::DbFlag;
use crate::cmd::bisect::RewindArgs;

/// Arguments for `pgarbor branch for-git`.
#[derive(clap::Args, Debug)]
pub struct BranchForGitArgs {
    /// Source branch to fork from when creating (default: the default branch).
    #[arg(long)]
    pub from: Option<String>,
    /// Prefix prepended to the sanitized git branch name.
    #[arg(long, default_value = "git/")]
    pub prefix: String,
    /// Create the PGArbor branch if it does not already exist.
    #[arg(long)]
    pub create: bool,
    /// Override git branch detection (`git rev-parse --abbrev-ref HEAD`).
    #[arg(long, value_name = "NAME")]
    pub git_branch: Option<String>,
    #[command(flatten)]
    pub db: DbFlag,
}
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths, serve_registry};

/// Threshold above which `branch create` / `serve` warns about a branch pinning exclusive space (256 MiB).
pub const PINNED_SPACE_WARN_BYTES: u64 = 256 * 1024 * 1024;

/// Protect or unprotect a branch (default branch is protected until unprotected).
pub fn set_protected(ctx: &mut Ctx, db_flag: &DbFlag, name: &str, protected: bool) -> CliResult<Exit> {
    let path = paths::resolve_db(None, db_flag.db.as_deref())?;
    let db = open::open_database(&path, &open::OpenSpec::existing())?;
    let res = db
        .engine()
        .branches()
        .set_protected(&BranchRef::name(name), protected)
        .map_err(CliError::from);
    let close_res = db.close();
    res?;
    close_res.map_err(CliError::from)?;
    let state = if protected { "protected" } else { "unprotected" };
    if ctx.json {
        ctx.emit_json(&serde_json::json!({ "branch": name, "protected": protected }))?;
    } else {
        ctx.out_line(&format!("branch \"{name}\" is now {state}"));
    }
    Ok(Exit::OK)
}

/// Create a branch at a specific timestamp (with offset) or LSN (`--at`).
/// Marks the branch as past-time (superuser-only unless `open_to_roles`).
pub fn create_at(
    ctx: &mut Ctx,
    db_flag: &DbFlag,
    name: &str,
    from: Option<&str>,
    at: &str,
    open_to_roles: bool,
) -> CliResult<Exit> {
    let target = AtTarget::parse(at).map_err(CliError::from)?;
    let path = paths::resolve_db(None, db_flag.db.as_deref())?;
    let db = open::open_database(&path, &open::OpenSpec::existing())?;
    let from_name = match from {
        Some(n) => n.to_string(),
        None => db
            .list_branches(false)?
            .into_iter()
            .find(|b| b.is_default)
            .map(|b| b.name)
            .ok_or_else(|| CliError::usage("database has no default branch: pass --from"))?,
    };
    let res = db
        .engine()
        .branches()
        .create_at(name, &BranchRef::name(&from_name), &target, open_to_roles)
        .map_err(CliError::from);
    let close_res = db.close();
    let rec = res?;
    close_res.map_err(CliError::from)?;
    if ctx.json {
        ctx.emit_json(&serde_json::json!({
            "name": rec.name,
            "id": rec.id.to_hyphenated(),
            "from": from_name,
            "at": at,
            "from_past": true,
            "open_to_roles": open_to_roles,
        }))?;
    } else {
        ctx.out_line(&format!(
            "created past-time branch \"{}\" from \"{}\" at {} (id {})",
            rec.name, from_name, at, rec.id
        ));
    }
    Ok(Exit::OK)
}

/// Reset a branch to a past timestamp (with offset) or LSN (`--at`), requiring `--confirm` and
/// preserving the old head as a named undo branch.
pub fn reset_at(
    ctx: &mut Ctx,
    db_flag: &DbFlag,
    name: &str,
    at: &str,
    confirm: bool,
    undo_name: Option<&str>,
) -> CliResult<Exit> {
    if !confirm {
        return Err(CliError::refused(format!(
            "resetting branch \"{name}\" to {at} discards commits after that point; pass --confirm"
        )));
    }
    let target = AtTarget::parse(at).map_err(CliError::from)?;
    let path = paths::resolve_db(None, db_flag.db.as_deref())?;
    let db = open::open_database(&path, &open::OpenSpec::existing())?;
    let undo_label = undo_name
        .map(str::to_string)
        .unwrap_or_else(|| format!("{name}-undo-{}", crate::humanize::now_unix_ms()));
    let res = db
        .engine()
        .branches()
        .reset_at(&BranchRef::name(name), &target, &undo_label, false)
        .map_err(CliError::from);
    let close_res = db.close();
    let (report, undo) = res?;
    close_res.map_err(CliError::from)?;
    if ctx.json {
        ctx.emit_json(&serde_json::json!({
            "branch": report.branch.name,
            "head_seq": report.branch.head_seq.0,
            "undo_branch": undo.name,
            "undo_branch_id": undo.id.to_hyphenated(),
        }))?;
    } else {
        ctx.out_line(&format!(
            "reset branch \"{}\" to {} (old head preserved as \"{}\")",
            report.branch.name, at, undo.name
        ));
    }
    Ok(Exit::OK)
}

/// Rewind a branch (default branch when `--branch` is omitted) to `--to <TIME|LSN>`,
/// requiring `--confirm` and preserving the old head as an undo branch.
pub fn rewind(ctx: &mut Ctx, args: &RewindArgs) -> CliResult<Exit> {
    let path = paths::resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    open::require_exists(&path)?;
    let branch = match args.branch.as_deref() {
        Some(name) => name.to_string(),
        None => {
            let db = open::open_database(&path, &open::OpenSpec::read_only())?;
            let found = db
                .list_branches(false)?
                .into_iter()
                .find(|b| b.is_default)
                .map(|b| b.name);
            let close_res = db.close();
            drop(db);
            close_res.map_err(CliError::from)?;
            found.ok_or_else(|| CliError::usage("database has no default branch: pass --branch"))?
        }
    };
    let db_flag = DbFlag { db: Some(path) };
    reset_at(
        ctx,
        &db_flag,
        &branch,
        &args.to,
        args.confirm,
        args.undo_name.as_deref(),
    )
}

/// Sweep expired branches (`deleted` after expiry, `purged` after history window).
pub fn sweep(ctx: &mut Ctx, db_flag: &DbFlag, now_unix_ms: Option<u64>) -> CliResult<Exit> {
    let path = paths::resolve_db(None, db_flag.db.as_deref())?;
    let db = open::open_database(&path, &open::OpenSpec::existing())?;
    let now = now_unix_ms.unwrap_or_else(crate::humanize::now_unix_ms);
    let res = db.engine().branches().sweep_expired(now, |_| false).map_err(CliError::from);
    let close_res = db.close();
    let report = res?;
    close_res.map_err(CliError::from)?;
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "swept: {} deleted, {} purged, {} skipped",
            report.deleted.len(),
            report.purged.len(),
            report.skipped.len()
        ));
    }
    Ok(Exit::OK)
}

/// Export a branch copying only reachable current pages, optionally excluding statistics samples.
pub fn export_branch_with_stats(
    db: &Database,
    name: &str,
    out: &std::path::Path,
    target_name: &str,
    include_snapshots: bool,
    include_statistics: bool,
    overwrite: bool,
) -> CliResult<pgarbor_branches::DetachReport> {
    let options = DetachOptions {
        strategy: DetachStrategy::Copy,
        target_name: target_name.to_string(),
        include_snapshots,
        include_statistics,
        overwrite,
        os_filesystem: true,
        ..DetachOptions::default()
    };
    db.export_branch(name, out, &options).map_err(CliError::from)
}

/// Emit a stderr warning when a branch pins more than [`PINNED_SPACE_WARN_BYTES`].
pub fn warn_if_heavy_branch(ctx: &mut Ctx, db: &Database, branch_id: &BranchId) {
    let Ok((spaces, _)) = db.engine().branches().space() else {
        return;
    };
    if let Some(s) = spaces.iter().find(|s| &s.id == branch_id) {
        if s.exclusive_bytes >= PINNED_SPACE_WARN_BYTES {
            let size = crate::humanize::bytes(s.exclusive_bytes).unwrap_or_else(|_| format!("{} B", s.exclusive_bytes));
            ctx.info(&format!("pgarbor: warning: branch \"{}\" pins {size} exclusively", s.name));
        }
    }
}

/// Map the current git branch (or `--git-branch`) to a sanitized PGArbor branch, optionally
/// creating it off `--from` (or the default branch), and emit the branch name + `DATABASE_URL` hint.
pub fn for_git(ctx: &mut Ctx, args: &BranchForGitArgs) -> CliResult<Exit> {
    let git_branch = match args.git_branch.as_deref() {
        Some(name) => name.trim().to_string(),
        None => detect_git_branch()?,
    };
    let branch_name = sanitize_git_branch(&args.prefix, &git_branch)?;
    let path = paths::resolve_db(None, args.db.db.as_deref())?;
    let spec = if args.create { open::OpenSpec::existing() } else { open::OpenSpec::read_only() };
    let (exists, created, from_branch) = match open::open_database(&path, &spec) {
        Ok(db) => {
            let res = (|| -> CliResult<(bool, bool, Option<String>)> {
                let branches = db.list_branches(false)?;
                if branches.iter().any(|b| b.name == branch_name) {
                    return Ok((true, false, None));
                }
                if !args.create {
                    return Ok((false, false, None));
                }
                let from = match args.from.as_deref() {
                    Some(name) => name.to_string(),
                    None => branches
                        .iter()
                        .find(|b| b.is_default)
                        .map(|b| b.name.clone())
                        .ok_or_else(|| CliError::usage("database has no default branch: pass --from"))?,
                };
                db.create_branch(&branch_name, &from)?;
                Ok((true, true, Some(from)))
            })();
            let close_res = db.close();
            let outcome = res?;
            close_res.map_err(CliError::from)?;
            outcome
        }
        Err(locked) if locked.exit == Exit::LOCKED => {
            let has_control = serve_registry::read_info(&path)?.is_some_and(|info| info.control.is_some());
            if !has_control {
                return Err(locked);
            }
            for_git_via_control(&args.db, &branch_name, args.from.as_deref(), args.create)?
        }
        Err(other) => return Err(other),
    };

    let (database_url, live) = build_routed_url_hint(&path, &branch_name);
    if ctx.json {
        ctx.emit_json(&serde_json::json!({
            "git_branch": git_branch,
            "branch": branch_name,
            "prefix": args.prefix,
            "from": from_branch,
            "exists": exists,
            "created": created,
            "database_url": database_url,
            "live": live,
        }))?;
    } else {
        let state = if created {
            format!("created from {}", from_branch.as_deref().unwrap_or("default"))
        } else if exists {
            "exists".to_string()
        } else {
            "missing; pass --create to create".to_string()
        };
        ctx.out_line(&format!("branch: {branch_name} ({state})"));
        ctx.out_line(&format!("DATABASE_URL={database_url}"));
    }
    Ok(Exit::OK)
}

#[derive(Clone, Default)]
struct CaptureBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CaptureBuf {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("capture buffer poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn for_git_via_control(
    db_flag: &DbFlag,
    branch_name: &str,
    explicit_from: Option<&str>,
    create: bool,
) -> CliResult<(bool, bool, Option<String>)> {
    use crate::branch_ops::{self, BranchOp};

    let list_out = CaptureBuf::default();
    let list_err = CaptureBuf::default();
    let mut list_ctx = Ctx::with_sinks(true, Box::new(list_out.clone()), Box::new(list_err));
    branch_ops::run(
        &mut list_ctx,
        db_flag,
        BranchOp::List { all: false, space: false, tree: false },
    )?;
    let list_bytes = list_out.0.lock().map(|b| b.clone()).unwrap_or_default();
    let list_json: serde_json::Value = serde_json::from_slice(&list_bytes)
        .map_err(|e| CliError::internal(format!("could not parse served branch list: {e}")))?;
    let branches = list_json
        .get("branches")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| CliError::internal("served branch list missing branches array"))?;
    if branches
        .iter()
        .any(|b| b.get("name").and_then(serde_json::Value::as_str) == Some(branch_name))
    {
        return Ok((true, false, None));
    }
    if !create {
        return Ok((false, false, None));
    }
    let from = match explicit_from {
        Some(name) => name.to_string(),
        None => branches
            .iter()
            .find(|b| b.get("is_default").and_then(serde_json::Value::as_bool) == Some(true))
            .and_then(|b| b.get("name").and_then(serde_json::Value::as_str))
            .map(str::to_string)
            .ok_or_else(|| CliError::usage("database has no default branch: pass --from"))?,
    };
    let create_out = CaptureBuf::default();
    let create_err = CaptureBuf::default();
    let mut create_ctx = Ctx::with_sinks(true, Box::new(create_out), Box::new(create_err));
    branch_ops::run(
        &mut create_ctx,
        db_flag,
        BranchOp::Create {
            name: branch_name.to_string(),
            from: Some(from.clone()),
            snapshot: None,
            copy_snapshots: false,
        },
    )?;
    Ok((true, true, Some(from)))
}

fn detect_git_branch() -> CliResult<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .map_err(|e| {
            CliError::usage(format!("could not run git to detect current branch: {e}"))
                .with_hint("run inside a git repository or pass --git-branch <name>")
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            "could not detect current git branch".to_string()
        } else {
            format!("could not detect current git branch: {detail}")
        };
        return Err(CliError::usage(msg)
            .with_hint("run inside a git repository or pass --git-branch <name>"));
    }
    let name = String::from_utf8(output.stdout)
        .map_err(|e| CliError::usage(format!("git branch name is not valid UTF-8: {e}")))?
        .trim()
        .to_string();
    Ok(name)
}

/// Sanitize `prefix` + `git_branch` into a valid PGArbor branch name.
pub fn sanitize_git_branch(prefix: &str, git_branch: &str) -> CliResult<String> {
    let raw_git = git_branch.trim();
    if raw_git.is_empty() {
        return Err(CliError::usage("git branch name must not be empty")
            .with_hint("pass --git-branch <name>"));
    }
    if raw_git == "HEAD" {
        return Err(CliError::usage("git HEAD is detached; cannot derive a branch name")
            .with_hint("check out a branch or pass --git-branch <name>"));
    }
    let clean_chars = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        let mut prev_slash = false;
        for ch in s.chars() {
            let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | '-') {
                ch
            } else {
                '-'
            };
            if mapped == '/' {
                if !prev_slash {
                    out.push('/');
                    prev_slash = true;
                }
            } else {
                out.push(mapped);
                prev_slash = false;
            }
        }
        out
    };
    let clean_prefix = clean_chars(prefix)
        .trim_start_matches(['-', '/'])
        .to_string();
    let clean_git = clean_chars(raw_git)
        .trim_matches(['-', '/'])
        .to_string();
    if clean_git.is_empty() {
        return Err(CliError::usage(format!(
            "git branch \"{raw_git}\" contains no valid branch name characters"
        )));
    }
    let mut combined = format!("{clean_prefix}{clean_git}");
    if combined.len() > pgarbor_branches::name::MAX_NAME_LEN {
        combined.truncate(pgarbor_branches::name::MAX_NAME_LEN);
        combined = combined.trim_end_matches(['-', '/']).to_string();
    }
    pgarbor_branches::name::validate_branch_name(&combined).map_err(CliError::from)?;
    Ok(combined)
}

fn percent_encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn build_routed_url_hint(db_path: &std::path::Path, branch_name: &str) -> (String, bool) {
    let info = serve_registry::read_info(db_path).ok().flatten();
    if let Some(info) = info {
        if let Some(direct) = info.listeners.iter().find(|l| l.branch == branch_name) {
            let host = if direct.host == "0.0.0.0" { "127.0.0.1" } else { direct.host.as_str() };
            return (crate::cmd::branch::url::format_url("postgres", host, direct.port, "postgres"), true);
        }
        if let Some(first) = info.listeners.first() {
            let host = if first.host == "0.0.0.0" { "127.0.0.1" } else { first.host.as_str() };
            let bracketed = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_string()
            };
            let url = format!(
                "postgres://postgres@{bracketed}:{}/postgres@{}?sslmode=disable",
                first.port,
                percent_encode_component(branch_name)
            );
            return (url, true);
        }
    }
    (
        format!(
            "postgres://postgres@127.0.0.1:5432/postgres@{}?sslmode=disable",
            percent_encode_component(branch_name)
        ),
        false,
    )
}

/// Render a [`CompareReport`] (including extra logical databases) as GitHub-flavored markdown.
pub fn render_compare_markdown(report: &CompareReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "### Branch compare: `{}` vs `{}`\n\n",
        report.a.name, report.b.name
    ));
    out.push_str(&format!(
        "- Identical: **{}**\n",
        if report.identical { "yes" } else { "no" }
    ));
    if let (Some(shared), Some(ex_a), Some(ex_b)) = (
        report.shared_pages,
        report.exclusive_pages_a,
        report.exclusive_pages_b,
    ) {
        out.push_str(&format!(
            "- Pages: {shared} shared, {ex_a} exclusive to `{}`, {ex_b} exclusive to `{}`\n",
            report.a.name, report.b.name
        ));
    }
    if !report.spaces.is_empty() {
        out.push_str("\n#### Database `postgres` (oid 5)\n\n| Space | Only in A | Only in B | Changed |\n|---|---:|---:|---:|\n");
        for s in &report.spaces {
            out.push_str(&format!(
                "| `{:?}` | {} | {} | {} |\n",
                s.space, s.only_in_a, s.only_in_b, s.changed
            ));
        }
    }
    for db in &report.extra_databases {
        out.push_str(&format!("\n#### Database oid {}\n\n", db.db_oid));
        if db.spaces.is_empty() {
            out.push_str("No differences.\n");
        } else {
            out.push_str("| Space | Only in A | Only in B | Changed |\n|---|---:|---:|---:|\n");
            for s in &db.spaces {
                out.push_str(&format!(
                    "| `{:?}` | {} | {} | {} |\n",
                    s.space, s.only_in_a, s.only_in_b, s.changed
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_branches::compare::{CompareSide, DatabaseCompareDiff, SpaceDiff, SpaceKind};
    use pgarbor_common::{CommitSeq, PageId};

    #[test]
    fn renders_multidb_markdown_summary() {
        let report = CompareReport {
            a: CompareSide { id: BranchId([1; 16]), name: "main".into(), root: PageId(1), head_seq: CommitSeq(1) },
            b: CompareSide { id: BranchId([2; 16]), name: "feat".into(), root: PageId(2), head_seq: CommitSeq(2) },
            same_root: false,
            identical: false,
            spaces: vec![SpaceDiff { space: SpaceKind::Relation(16384), only_in_a: 0, only_in_b: 2, changed: 1, samples: vec![] }],
            truncated: false,
            a_is_parent_of_b: true,
            b_is_parent_of_a: false,
            shared_pages: Some(10),
            exclusive_pages_a: Some(1),
            exclusive_pages_b: Some(3),
            extra_databases: vec![DatabaseCompareDiff {
                db_oid: 16384,
                root_a: PageId(3),
                root_b: PageId(4),
                same_root: false,
                identical: false,
                spaces: vec![SpaceDiff { space: SpaceKind::Catalog, only_in_a: 0, only_in_b: 1, changed: 0, samples: vec![] }],
                truncated: false,
            }],
        };
        let md = render_compare_markdown(&report);
        assert!(md.contains("Database `postgres` (oid 5)"));
        assert!(md.contains("Database oid 16384"));
    }

    #[test]
    fn sanitizes_git_branch_names_and_rejects_detached_head() {
        assert_eq!(sanitize_git_branch("git/", "feat/login").unwrap(), "git/feat/login");
        assert_eq!(sanitize_git_branch("git/", "feature login@v2").unwrap(), "git/feature-login-v2");
        assert_eq!(sanitize_git_branch("work/", "/a//b/").unwrap(), "work/a/b");
        assert_eq!(sanitize_git_branch("", "main").unwrap(), "main");
        assert_eq!(sanitize_git_branch("/-bad/", "fix").unwrap(), "bad/fix");
        let long = "a".repeat(250);
        assert_eq!(sanitize_git_branch("git/", &long).unwrap().len(), 200);
        assert!(sanitize_git_branch("git/", "HEAD").is_err());
        assert!(sanitize_git_branch("git/", "").is_err());
        assert!(sanitize_git_branch("git/", "///---").is_err());
    }

    #[test]
    fn for_git_routes_through_control_socket_when_served() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("served.pga");
        let db = pgarbor::Database::create(&path, pgarbor::OpenOptions::default()).expect("create");
        let main = db.list_branches(false).expect("branches").remove(0);
        let info = crate::reports::ServeInfo {
            format: crate::serve_registry::INFO_FORMAT.into(),
            pid: std::process::id(),
            db_path: std::fs::canonicalize(&path).expect("canon").display().to_string(),
            db_uuid: db.engine().container().db_uuid().to_hyphenated(),
            started_unix_ms: 0,
            listeners: vec![crate::reports::ListenerInfo {
                branch: main.name.clone(),
                branch_id: Some(main.id.clone()),
                host: "127.0.0.1".into(),
                port: 5432,
                socket_dir: None,
                on_demand: false,
            }],
            control: None,
            branch_routing: true,
            auto_branch: false,
        };
        crate::serve_registry::write_info(&path, &info).expect("write info");
        let control = crate::control::ControlServer::start(
            db.clone(),
            crate::control::ControlConfig {
                db_path: path.clone(),
                primary_branch: main.name.clone(),
                primary_branch_id: BranchId::parse(&main.id).expect("id"),
                primary_host: "127.0.0.1".into(),
                primary_port: 5432,
                template: pgarbor_wire::ServerConfig::loopback("main"),
            },
        )
        .expect("start control");

        let args = BranchForGitArgs {
            from: None,
            prefix: "git/".into(),
            create: true,
            git_branch: Some("feat/served-create".into()),
            db: DbFlag { db: Some(path.clone()) },
        };
        let out = CaptureBuf::default();
        let err = CaptureBuf::default();
        let mut ctx = Ctx::with_sinks(true, Box::new(out.clone()), Box::new(err));
        let exit = for_git(&mut ctx, &args).expect("for_git via control socket");
        assert_eq!(exit, Exit::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&out.0.lock().expect("lock")).expect("json output");
        assert_eq!(json["branch"], "git/feat/served-create");
        assert_eq!(json["created"], true);
        assert_eq!(json["exists"], true);
        assert!(db.list_branches(false).expect("list").iter().any(|b| b.name == "git/feat/served-create"));

        // Running again sees the existing branch without failing.
        let out2 = CaptureBuf::default();
        let mut ctx2 = Ctx::with_sinks(true, Box::new(out2.clone()), Box::new(CaptureBuf::default()));
        for_git(&mut ctx2, &args).expect("second for_git");
        let json2: serde_json::Value =
            serde_json::from_slice(&out2.0.lock().expect("lock")).expect("json2");
        assert_eq!(json2["created"], false);
        assert_eq!(json2["exists"], true);

        control.stop().expect("stop control");
        let _ = crate::serve_registry::remove_info(&path);
        db.close().expect("close");
    }

    #[test]
    fn rewind_requires_confirm_and_preserves_undo_branch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rewind.pga");
        let db = Database::create(&path, pgarbor::OpenOptions::default()).expect("create");
        {
            let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
            s.simple_query("CREATE TABLE items (id int primary key, v text)").expect("create t");
            s.simple_query("INSERT INTO items VALUES (1, 'v1')").expect("insert 1");
        }
        let mgr = db.engine().branches();
        let rec1 = mgr.get(&BranchRef::name("main")).expect("get main 1");
        let lsn1 = AtTarget::format_lsn(pgarbor_branches::history::commit_seq_to_lsn(rec1.head_seq));
        mgr.record_history_point(
            &BranchRef::Id(rec1.id),
            pgarbor_branches::manager::HistoryPoint {
                commit_seq: rec1.head_seq,
                lsn: pgarbor_branches::history::commit_seq_to_lsn(rec1.head_seq),
                time_unix_us: 1_000_000,
                data_root: rec1.data_root,
                extra_databases: Vec::new(),
                kind: "commit".to_string(),
            },
        )
        .expect("record 1");
        {
            let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
            s.simple_query("INSERT INTO items VALUES (2, 'v2')").expect("insert 2");
        }
        // Unprotect main so rewind can reset it.
        mgr.set_protected(&BranchRef::name("main"), false).expect("unprotect");
        db.close().expect("close");
        drop(db);

        let unconfirmed = RewindArgs {
            file: Some(path.clone()),
            to: lsn1.clone(),
            branch: None,
            confirm: false,
            undo_name: Some("before-rewind".to_string()),
            db: DbFlag::default(),
        };
        let mut ctx = Ctx::with_sinks(true, Box::new(CaptureBuf::default()), Box::new(CaptureBuf::default()));
        let err = rewind(&mut ctx, &unconfirmed).expect_err("must require --confirm");
        assert_eq!(err.exit, Exit::REFUSED);

        let confirmed = RewindArgs { confirm: true, ..unconfirmed };
        let out = CaptureBuf::default();
        let mut ctx = Ctx::with_sinks(true, Box::new(out.clone()), Box::new(CaptureBuf::default()));
        let exit = rewind(&mut ctx, &confirmed).expect("rewind ok");
        assert_eq!(exit, Exit::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&out.0.lock().expect("lock")).expect("json");
        assert_eq!(json["branch"], "main");
        assert_eq!(json["undo_branch"], "before-rewind");

        let db2 = Database::open(&path, pgarbor::OpenOptions::default()).expect("reopen");
        let mut s_main = db2.session("main", pgarbor::SessionOptions::default()).expect("s_main");
        let r_main = s_main.simple_query("SELECT count(*) FROM items").expect("count main");
        let mut s_undo = db2.session("before-rewind", pgarbor::SessionOptions::default()).expect("s_undo");
        let r_undo = s_undo.simple_query("SELECT count(*) FROM items").expect("count undo");
        let count_of = |res: Vec<pgarbor::StatementOutput>| -> String {
            match &res[0].result {
                pgarbor::StatementResult::Rows { rows, .. } => format!("{:?}", rows[0][0]),
                other => panic!("expected rows, got {other:?}"),
            }
        };
        assert_eq!(count_of(r_main), "Int8(1)");
        assert_eq!(count_of(r_undo), "Int8(2)");
        drop(s_main);
        drop(s_undo);
        db2.close().expect("close");
    }
}
