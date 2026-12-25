//! Branch DX helpers for B2-B5: protection, `--at` create/reset with undo branch, expiry sweep,
//! `--no-statistics` export, pinning warnings, and markdown review formatting.
use pgarbor::Database;
use pgarbor_branches::compare::CompareReport;
use pgarbor_branches::options::{AtTarget, BranchRef, DetachOptions, DetachStrategy};
use pgarbor_common::BranchId;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths};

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
}
