//! Branch undo/delete/status MCP tools split from `mcp_resources.rs`.
use super::super::*;
use super::super::mcp_branch::EPHEMERAL_BRANCH_SEQ;
use super::super::mcp_tools::{branch_is_protected, opt_bool, opt_str, protected_branch_error, req_str};

fn default_undo_backup_name(branch: &str) -> String {
    let suffix = format!(
        "-undo-{}-{}",
        crate::humanize::now_unix_ms(),
        EPHEMERAL_BRANCH_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let max_prefix = pgarbor_branches::name::MAX_NAME_LEN.saturating_sub(suffix.len());
    let mut prefix = branch.to_string();
    if prefix.len() > max_prefix {
        prefix.truncate(max_prefix);
        prefix = prefix.trim_end_matches(['-', '/']).to_string();
    }
    if prefix.is_empty() {
        format!("undo-{}-{}", crate::humanize::now_unix_ms(), EPHEMERAL_BRANCH_SEQ.fetch_add(1, Ordering::Relaxed))
    } else {
        format!("{prefix}{suffix}")
    }
}

pub(in crate::cmd::mcp) fn call_branch_undo(
    db: &Database,
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let branch = req_str(args, "branch")?;
    let to_opt = opt_str(args, "to")?;
    let undo_backup = opt_str(args, "undo_backup")?;
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    if config.read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch undo is not permitted in read-only mode",
        ))));
    }

    let is_protected = branch_is_protected(db, config, branch);
    let allow_protected = config.allow_protected_writes || confirm_protected;
    if is_protected && !allow_protected {
        return Ok(protected_branch_error(branch, "pgarbor_branch_undo"));
    }

    let mgr = db.engine().branches();
    let rec = match mgr.get(&BranchRef::name(branch)) {
        Ok(r) => r,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    let backup_name = undo_backup
        .map(str::to_string)
        .unwrap_or_else(|| default_undo_backup_name(branch));

    let outcome = match to_opt {
        Some(target_str) => {
            if let Ok(at_target) = AtTarget::parse(target_str) {
                mgr.reset_at(&BranchRef::name(branch), &at_target, &backup_name, allow_protected)
                    .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else if rec.snapshot(target_str).is_some() {
                mgr.reset_with_undo(
                    &BranchRef::name(branch),
                    &ResetTarget::Snapshot(target_str.to_string()),
                    &backup_name,
                    allow_protected,
                )
                .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else if mgr.get(&BranchRef::name(target_str)).is_ok() {
                mgr.reset_with_undo(
                    &BranchRef::name(branch),
                    &ResetTarget::Branch(BranchRef::name(target_str)),
                    &backup_name,
                    allow_protected,
                )
                .map(|(report, undo)| (target_str.to_string(), report, undo))
            } else {
                Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "undo target \"{target_str}\" is not a valid timestamp/LSN, snapshot on \"{branch}\", or active branch"
                    ),
                ))
            }
        }
        None => {
            let points = match mgr.history_points(&BranchRef::name(branch)) {
                Ok(p) => p,
                Err(err) => return Ok(tool_err(pg_error_value(&err))),
            };
            let Some(prior) = points.iter().rfind(|p| p.commit_seq < rec.head_seq) else {
                return Ok(tool_err(pg_error_value(
                    &PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("branch \"{branch}\" has no prior commit, snapshot, or fork point to undo to"),
                    )
                    .with_hint("Pass \"to\" or create a snapshot before making changes."),
                )));
            };
            let at_target = AtTarget::Lsn(prior.lsn);
            let label = AtTarget::format_lsn(prior.lsn);
            mgr.reset_at(&BranchRef::name(branch), &at_target, &backup_name, allow_protected)
                .map(|(report, undo)| (label, report, undo))
        }
    };

    match outcome {
        Ok((restored_to, report, undo_rec)) => Ok(tool_ok(json!({
            "branch": report.branch.name,
            "restored_to": restored_to,
            "backup_branch": undo_rec.name,
            "backup_branch_id": undo_rec.id.to_hyphenated(),
            "head_seq": report.branch.head_seq.0
        }))),
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}

pub(in crate::cmd::mcp) fn call_branch_delete(
    db: &Database,
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let branch = req_str(args, "branch")?;
    let confirm_protected = opt_bool(args, "confirm_protected")?;
    if config.read_only {
        return Ok(tool_err(pg_error_value(&PgError::new(
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "branch deletion is not permitted in read-only mode",
        ))));
    }

    let mgr = db.engine().branches();
    let rec = match mgr.get(&BranchRef::name(branch)) {
        Ok(r) => r,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    if let Ok(Some(def)) = mgr.default_branch()
        && def.id == rec.id
    {
        return Ok(tool_err(pg_error_value(&pgarbor_branches::error::cannot_delete_default(branch))));
    }
    let is_protected = branch_is_protected(db, config, branch);
    if is_protected && !config.allow_protected_writes && !confirm_protected {
        return Ok(protected_branch_error(branch, "pgarbor_branch_delete"));
    }
    match db.delete_branch(branch, false) {
        Ok(info) => Ok(tool_ok(json!({
            "branch": info.name,
            "id": info.id,
            "deleted": true,
            "retained": true
        }))),
        Err(err) => Ok(tool_err(pg_error_value(&err))),
    }
}

pub(super) fn collect_branch_statuses(db: &Database, config: &McpConfig) -> Result<Vec<Value>, PgError> {
    let branches = db.list_branches(false)?;
    let mgr = db.engine().branches();
    let spaces = mgr.space().ok().map(|(s, _)| s);
    let items = branches
        .iter()
        .map(|info| build_branch_status(db, config, mgr, spaces.as_deref(), info))
        .collect();
    Ok(items)
}

fn build_branch_status(
    db: &Database,
    config: &McpConfig,
    mgr: &pgarbor_branches::BranchManager,
    spaces: Option<&[pgarbor_branches::space::BranchSpace]>,
    info: &pgarbor::BranchInfo,
) -> Value {
    let bid = BranchId::parse(&info.id);
    let db_protected = bid
        .as_ref()
        .and_then(|id| mgr.is_protected(id).ok())
        .unwrap_or(info.is_default);
    let protected = db_protected || info.is_default || config.protected_branches.contains(&info.name);
    let dx = bid.as_ref().and_then(|id| mgr.dx_meta(id).ok());
    let pages = bid.as_ref().and_then(|id| {
        spaces.and_then(|all| {
            all.iter().find(|s| &s.id == id).map(|s| {
                json!({
                    "pages": s.pages,
                    "exclusive_pages": s.exclusive_pages,
                    "bytes": s.bytes,
                    "exclusive_bytes": s.exclusive_bytes
                })
            })
        })
    });
    let diff_summary = match db.diff_branch(&info.name, &DiffBase::ForkPoint) {
        Ok(d) => json!({
            "has_fork_point": true,
            "base_seq": d.base_seq,
            "head_seq": d.head_seq,
            "change_count": d.schema.len(),
            "rendered": render_diff(&d.schema)
        }),
        Err(_) => json!({
            "has_fork_point": false,
            "change_count": 0,
            "rendered": ""
        }),
    };
    json!({
        "name": info.name,
        "id": info.id,
        "parent": info.parent,
        "is_default": info.is_default,
        "protected": protected,
        "head_seq": info.head_seq,
        "snapshots": info.snapshots,
        "created_unix_ms": info.created_unix_ms,
        "updated_unix_ms": info.updated_unix_ms,
        "expires_unix_ms": dx.as_ref().and_then(|m| m.expires_unix_ms),
        "ephemeral": dx.as_ref().is_some_and(|m| m.ephemeral),
        "from_past": dx.as_ref().is_some_and(|m| m.from_past),
        "last_connected_unix_ms": dx.as_ref().and_then(|m| m.last_connected_unix_ms),
        "port": dx.as_ref().and_then(|m| m.port),
        "pages": pages,
        "diff_summary": diff_summary
    })
}

pub(in crate::cmd::mcp) fn call_branch_status(
    db: &Database,
    config: &McpConfig,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let target = opt_str(args, "branch")?;
    let branches = match db.list_branches(false) {
        Ok(b) => b,
        Err(err) => return Ok(tool_err(pg_error_value(&err))),
    };
    let mgr = db.engine().branches();
    let spaces = mgr.space().ok().map(|(s, _)| s);

    if let Some(name) = target {
        let Some(info) = branches.iter().find(|b| b.name == name) else {
            return Ok(tool_err(pg_error_value(&pgarbor_branches::error::branch_not_found(name))));
        };
        return Ok(tool_ok(build_branch_status(db, config, mgr, spaces.as_deref(), info)));
    }

    let items: Vec<Value> = branches
        .iter()
        .map(|info| build_branch_status(db, config, mgr, spaces.as_deref(), info))
        .collect();
    Ok(tool_ok(json!({ "branches": items })))
}
