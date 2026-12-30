//! Branch, snapshot, diff, undo, compaction, and version FFI entry points.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor_common::{PgError, SqlState};

use super::{FfiError, Handle, Outcome, get_database, guard, write_json_string};

/// Create branch `name` from branch `from` (`Database::create_branch`).
// CONTRACT
pub fn branch_create(db: Handle, name: &str, from: &str) -> std::result::Result<(), FfiError> {
    guard(|| -> Outcome<()> {
        let database = get_database(db)?;
        database.create_branch(name, from)?;
        Ok(())
    })
}

/// Live branches and named snapshots from a single committed directory view.
// CONTRACT
pub fn branch_directory_json(db: Handle) -> std::result::Result<String, FfiError> {
    guard(|| -> Outcome<String> {
        let records = get_database(db)?.engine().branches().list(false)?;
        let names: HashMap<_, _> = records.iter().map(|r| (r.id, r.name.as_str())).collect();
        let mut out = String::from("[");
        for (i, rec) in records.iter().enumerate() {
            if i != 0 { out.push(','); }
            out.push_str(r#"{"name":"#);
            write_json_string(&mut out, &rec.name);
            out.push_str(r#","from":"#);
            let parent = rec.parent.and_then(|id| names.get(&id).copied()).unwrap_or("");
            write_json_string(&mut out, parent);
            out.push_str(r#","snapshots":["#);
            for (j, snap) in rec.snapshots.iter().enumerate() {
                if j != 0 { out.push(','); }
                out.push_str(r#"{"label":"#);
                write_json_string(&mut out, &snap.label);
                out.push_str(r#","sequence":"#);
                write_json_string(&mut out, &snap.created_seq.0.to_string());
                out.push('}');
            }
            out.push_str("]}");
        }
        out.push(']');
        Ok(out)
    })
}

/// Pin the committed postgres root on a live branch.
// CONTRACT
pub fn snapshot_create(db: Handle, branch: &str, label: &str) -> std::result::Result<(), FfiError> {
    guard(|| -> Outcome<()> {
        get_database(db)?.create_snapshot(branch, label)?;
        Ok(())
    })
}

/// Recover into a new branch without moving the source head.
// CONTRACT
pub fn branch_from_snapshot(db: Handle, name: &str, branch: &str, label: &str) -> std::result::Result<(), FfiError> {
    guard(|| -> Outcome<()> {
        get_database(db)?.create_branch_from_snapshot(name, branch, label)?;
        Ok(())
    })
}

/// Names of the live (not deleted) branches.
// CONTRACT
pub fn branch_list(db: Handle) -> std::result::Result<Vec<String>, FfiError> {
    guard(|| -> Outcome<Vec<String>> {
        let database = get_database(db)?;
        let branches = database.list_branches(false)?;
        Ok(branches.into_iter().map(|b| b.name).collect())
    })
}

/// Delete branch `name` (`Database::delete_branch` with `force = false`).
// CONTRACT
pub fn branch_delete(db: Handle, name: &str) -> std::result::Result<(), FfiError> {
    guard(|| -> Outcome<()> {
        let database = get_database(db)?;
        database.delete_branch(name, false)?;
        Ok(())
    })
}

/// Schema diff of `name` against `against` (or its fork point when `None`) as JSON.
// CONTRACT
pub fn branch_diff_json(db: Handle, name: &str, against: Option<&str>) -> std::result::Result<String, FfiError> {
    guard(|| -> Outcome<String> {
        let base = match against {
            Some(other) => pgarbor_branches::DiffBase::Branch(pgarbor_branches::BranchRef::name(other)),
            None => pgarbor_branches::DiffBase::ForkPoint,
        };
        let diff = get_database(db)?.diff_branch(name, &base)?;
        let rendered = pgarbor_catalog::diff::render_diff(&diff.schema);
        let mut out = String::from("{\"branch\":");
        write_json_string(&mut out, &diff.branch);
        out.push_str(",\"against\":");
        match against {
            Some(other) => write_json_string(&mut out, other),
            None => out.push_str("null"),
        }
        let _ = write!(out, ",\"base_seq\":{},\"head_seq\":{},\"rendered\":", diff.base_seq, diff.head_seq);
        write_json_string(&mut out, &rendered);
        out.push_str(",\"schema\":[");
        for (i, c) in diff.schema.iter().enumerate() {
            if i != 0 {
                out.push(',');
            }
            let kind = match c.kind {
                pgarbor_catalog::diff::ChangeKind::Added => "added",
                pgarbor_catalog::diff::ChangeKind::Removed => "removed",
                pgarbor_catalog::diff::ChangeKind::Modified => "modified",
            };
            out.push_str("{\"kind\":");
            write_json_string(&mut out, kind);
            out.push_str(",\"object_type\":");
            write_json_string(&mut out, c.object_type);
            out.push_str(",\"name\":");
            write_json_string(&mut out, &c.name);
            out.push_str(",\"details\":[");
            for (j, d) in c.details.iter().enumerate() {
                if j != 0 {
                    out.push(',');
                }
                write_json_string(&mut out, d);
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        Ok(out)
    })
}

/// Reset branch `name` to match the head of `to_branch` (`force = false`).
// CONTRACT
pub fn branch_reset(db: Handle, name: &str, to_branch: &str) -> std::result::Result<(), FfiError> {
    guard(|| -> Outcome<()> {
        let database = get_database(db)?;
        database.reset_branch(
            name,
            pgarbor_branches::ResetTarget::Branch(pgarbor_branches::BranchRef::name(to_branch)),
            false,
        )?;
        Ok(())
    })
}

static FFI_UNDO_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_undo_backup_name(branch: &str) -> String {
    let ms = pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = FFI_UNDO_SEQ.fetch_add(1, Ordering::Relaxed);
    let suffix = format!("-undo-{ms}-{seq}");
    let max_prefix = pgarbor_branches::name::MAX_NAME_LEN.saturating_sub(suffix.len());
    let mut prefix = branch.to_string();
    if prefix.len() > max_prefix {
        prefix.truncate(max_prefix);
        prefix = prefix.trim_end_matches(['-', '/']).to_string();
    }
    if prefix.is_empty() {
        format!("undo-{ms}-{seq}")
    } else {
        format!("{prefix}{suffix}")
    }
}

/// Rewind `name` to `to` (timestamp/LSN, snapshot label on `name`, or active branch name) or to
/// the most recent prior history point when `to` is `None`, preserving the previous head as a
/// backup branch named `undo_backup` (or an auto-generated name). Returns the backup branch name.
// CONTRACT
pub fn branch_undo(
    db: Handle,
    name: &str,
    to: Option<&str>,
    undo_backup: Option<&str>,
) -> std::result::Result<String, FfiError> {
    guard(|| -> Outcome<String> {
        let database = get_database(db)?;
        let mgr = database.engine().branches();
        let branch_ref = pgarbor_branches::BranchRef::name(name);
        let rec = mgr.get(&branch_ref)?;
        let backup_name = match undo_backup {
            Some(label) => label.to_string(),
            None => default_undo_backup_name(name),
        };
        let undo_rec = match to {
            Some(target_str) => {
                if let Ok(at_target) = pgarbor_branches::options::AtTarget::parse(target_str) {
                    mgr.reset_at(&branch_ref, &at_target, &backup_name, false)?.1
                } else if rec.snapshot(target_str).is_some() {
                    mgr.reset_with_undo(
                        &branch_ref,
                        &pgarbor_branches::ResetTarget::Snapshot(target_str.to_string()),
                        &backup_name,
                        false,
                    )?.1
                } else if mgr.get(&pgarbor_branches::BranchRef::name(target_str)).is_ok() {
                    mgr.reset_with_undo(
                        &branch_ref,
                        &pgarbor_branches::ResetTarget::Branch(pgarbor_branches::BranchRef::name(target_str)),
                        &backup_name,
                        false,
                    )?.1
                } else {
                    return Err(PgError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!(
                            "undo target \"{target_str}\" is not a valid timestamp/LSN, snapshot on \"{name}\", or active branch"
                        ),
                    )
                    .into());
                }
            }
            None => {
                let points = mgr.history_points(&branch_ref)?;
                let Some(prior) = points.iter().rfind(|p| p.commit_seq < rec.head_seq) else {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("branch \"{name}\" has no prior commit, snapshot, or fork point to undo to"),
                    )
                    .with_hint("Pass \"to\" or create a snapshot before making changes.")
                    .into());
                };
                let at_target = pgarbor_branches::options::AtTarget::Lsn(prior.lsn);
                mgr.reset_at(&branch_ref, &at_target, &backup_name, false)?.1
            }
        };
        Ok(undo_rec.name)
    })
}

/// Rewrite the container without unreachable pages (`Database::compact`).
// CONTRACT
pub fn compact(db: Handle) -> std::result::Result<(), FfiError> {
    guard(|| -> Outcome<()> {
        get_database(db)?.compact()?;
        Ok(())
    })
}

/// Server version string reported by the engine (`SHOW server_version`).
pub fn version() -> &'static str {
    pgarbor_common::PG_VERSION
}
