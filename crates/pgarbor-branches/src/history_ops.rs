use super::*;
use crate::directory;
use crate::name;
use crate::ops::OpCtx;
use crate::options::{BranchRef, CreateOptions, ResetOptions, ResetTarget};
use crate::record::{
    BranchRecord, ForkBase, ForkPoint, ForkStatus, NamedSnapshot, SnapshotKind,
    MAX_SNAPSHOTS_PER_BRANCH,
};
use pgarbor_common::{KvRead, KvWrite, Oid};
use pgarbor_storage::gc::disk_usage_warning;
use pgarbor_storage::Snapshot;

/// Record a commit history entry for `branch_id` with monotonic timestamp `max(clock_us, prev + 1)`.
/// Caller must set `FEATURE_HISTORY_RECLAIM` on the enclosing `WriteTxn` before committing.
pub fn record_history_commit(
    dir: &mut dyn KvWrite,
    branch_id: &BranchId,
    commit_seq: CommitSeq,
    clock_us: u64,
    data_root: PageId,
    extra_databases: &[DatabaseRoot],
) -> Result<HistoryEntry> {
    let prev = directory::latest_history_entry(&*dir, branch_id)?;
    let time_us = match prev {
        Some(p) => clock_us.max(p.time_us.saturating_add(1)),
        None => clock_us,
    };
    let entry = HistoryEntry {
        branch: *branch_id,
        commit_seq,
        time_us,
        data_root,
        extra_databases: extra_databases.to_vec(),
    };
    directory::store_history_entry(dir, &entry)?;
    Ok(entry)
}

/// Atomically advance a branch head and write its `(branch, commit_seq) -> (time_us, data_root, extra_dbs)`
/// history entry in the same directory update.
pub fn advance_head_with_history(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    id: &BranchId,
    expected_generation: u64,
    db_oid: Oid,
    new_root: PageId,
    clock_us: u64,
) -> Result<(BranchRecord, HistoryEntry)> {
    let rec = crate::ops::advance_head(dir, ctx, id, expected_generation, db_oid, new_root)?;
    let entry = record_history_commit(
        dir,
        &rec.id,
        ctx.commit_seq,
        clock_us,
        rec.data_root,
        &rec.extra_databases,
    )?;
    Ok((rec, entry))
}

/// Resolve a [`HistoryTarget`] against a branch's retained history entries.
pub fn resolve_history_target(
    dir: &dyn KvRead,
    branch: &BranchRecord,
    target: &HistoryTarget,
) -> Result<HistoryEntry> {
    match target {
        HistoryTarget::TimeUs(t) => directory::lookup_history_at_time(dir, &branch.id, &branch.name, *t),
        HistoryTarget::Lsn(lsn) => directory::lookup_history_at_lsn(dir, &branch.id, &branch.name, *lsn),
        HistoryTarget::CommitSeq(seq) => {
            directory::lookup_history_at_lsn(dir, &branch.id, &branch.name, commit_seq_to_lsn(*seq))
        }
    }
}

/// Create a branch from a historical entry inside ONE directory update (call under the writer lock
/// so a concurrent trim cannot drop the entry between lookup and branch creation).
pub fn create_branch_at(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    name: &str,
    source_branch: &BranchRef,
    target: &HistoryTarget,
    opts: &CreateOptions,
) -> Result<(BranchRecord, HistoryEntry)> {
    name::validate_branch_name(name)?;
    if directory::lookup_name(&*dir, name)?.is_some() {
        return Err(error::branch_exists(name));
    }
    let src = directory::resolve(&*dir, source_branch)?;
    let entry = resolve_history_target(&*dir, &src, target)?;
    let id = opts.id.unwrap_or_else(crate::ops::new_branch_id);
    if directory::load_record(&*dir, &id)?.is_some() {
        return Err(PgError::new(
            SqlState::DUPLICATE_OBJECT,
            format!("branch with id {id} already exists"),
        ));
    }
    let mut rec = BranchRecord::new_active(
        id,
        name,
        Some(src.id),
        entry.data_root,
        ctx.commit_seq,
        ctx.now_unix_ms,
    );
    rec.extra_databases = entry.extra_databases.clone();
    rec.fork = Some(ForkPoint {
        source: src.id,
        seq: entry.commit_seq,
        unix_ms: entry.time_us / 1_000,
        base: ForkBase::Retained {
            root: entry.data_root,
            databases: entry.extra_databases.clone(),
        },
    });
    directory::store_record(dir, &rec)?;
    directory::store_name(dir, name, &id)?;
    let new_entry = record_history_commit(
        dir,
        &rec.id,
        ctx.commit_seq,
        ctx.now_unix_ms.saturating_mul(1_000),
        rec.data_root,
        &rec.extra_databases,
    )?;
    Ok((rec, new_entry))
}

/// Reset a branch to a historical entry inside ONE directory update (call under the writer lock).
/// Keeps the old head as a named recovery snapshot when `opts.recovery_snapshot` is set, bumps
/// `generation`, and records a new history entry for the reset commit itself.
pub fn reset_at(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    branch: &BranchRef,
    target: &HistoryTarget,
    opts: &ResetOptions,
    clock_us: u64,
) -> Result<(ResetReport, HistoryEntry)> {
    let mut rec = directory::resolve(&*dir, branch)?;
    directory::require_no_prepared(&*dir, &rec.id, &rec.name)?;
    let entry = resolve_history_target(&*dir, &rec, target)?;
    let recovery_label = match opts.recovery_snapshot.as_deref() {
        Some(label) => {
            name::validate_snapshot_label(label)?;
            check_snapshot_slot(&rec, label)?;
            Some(label)
        }
        None => None,
    };
    let generation = rec
        .generation
        .checked_add(1)
        .ok_or_else(|| PgError::internal("branch generation overflow"))?;
    let previous_root = rec.data_root;
    let previous_fork = rec.known_fork();
    if let Some(label) = recovery_label {
        rec.snapshots.push(NamedSnapshot {
            label: label.to_string(),
            root: previous_root,
            created_seq: ctx.commit_seq,
            created_unix_ms: ctx.now_unix_ms,
            kind: SnapshotKind::ResetRecovery,
            fork: previous_fork,
        });
    }
    rec.data_root = entry.data_root;
    rec.extra_databases = entry.extra_databases.clone();
    rec.head_seq = ctx.commit_seq;
    rec.generation = generation;
    rec.updated_unix_ms = ctx.now_unix_ms;
    directory::store_record(dir, &rec)?;
    let new_entry = record_history_commit(
        dir,
        &rec.id,
        ctx.commit_seq,
        clock_us,
        rec.data_root,
        &rec.extra_databases,
    )?;
    Ok((
        ResetReport {
            branch: rec,
            previous_root,
            new_root: entry.data_root,
            recovery_snapshot: recovery_label.map(str::to_string),
        },
        new_entry,
    ))
}

/// Apply retention policy (`history_window` 24h, `history_size` 1 GiB, strict 10-minute floor).
/// Never trims entries inside the last 10 minutes (not by time, size, or disk pressure), and
/// always retains the newest entry of each branch.
pub fn trim_history(
    dir: &mut dyn KvWrite,
    policy: &HistoryPolicy,
    now_us: u64,
    estimated_history_bytes: u64,
    disk_pressure: bool,
) -> Result<TrimHistoryReport> {
    let mut warnings = Vec::new();
    if let Some(w) = disk_usage_warning(estimated_history_bytes, policy.max_size_bytes, "history") {
        warnings.push(w);
    }

    let floor_us = policy.effective_floor_us();
    let branches = directory::list(&*dir, true)?;
    let mut all_entries: Vec<HistoryEntry> = Vec::new();
    let mut latest_per_branch: HashSet<(BranchId, u64)> = HashSet::new();
    for b in &branches {
        let entries = directory::list_history(&*dir, &b.id)?;
        if let Some(last) = entries.last() {
            latest_per_branch.insert((last.branch, last.commit_seq.0));
        }
        all_entries.extend(entries);
    }
    all_entries.sort_by_key(|e| (e.time_us, e.commit_seq.0, e.branch));

    let total_entries = all_entries.len() as u64;
    let floor_cutoff = now_us.saturating_sub(floor_us);
    let window_cutoff = now_us.saturating_sub(policy.window_us.max(floor_us));

    let mut cur_bytes = estimated_history_bytes;
    let mut removed = 0u64;
    let mut floor_protected = 0u64;
    let mut reason = TrimReason::None;
    let mut remaining: Vec<HistoryEntry> = Vec::with_capacity(all_entries.len());

    // Proportional byte estimate per entry when callers pass aggregate history bytes.
    let avg_entry_bytes = estimated_history_bytes
        .checked_div(total_entries)
        .map_or(0, |n| n.max(1));

    for entry in all_entries {
        let is_latest = latest_per_branch.contains(&(entry.branch, entry.commit_seq.0));
        let protected_by_floor = entry.time_us >= floor_cutoff;
        if protected_by_floor {
            floor_protected += 1;
            remaining.push(entry);
            continue;
        }
        if is_latest {
            remaining.push(entry);
            continue;
        }
        let expired_by_time = entry.time_us < window_cutoff;
        let over_size_cap = policy.max_size_bytes > 0 && cur_bytes > policy.max_size_bytes;
        if expired_by_time || over_size_cap || disk_pressure {
            directory::delete_history_entry(dir, &entry.branch, entry.commit_seq)?;
            removed += 1;
            cur_bytes = cur_bytes.saturating_sub(avg_entry_bytes.max(entry.encoded_len() as u64));
            if reason == TrimReason::None {
                reason = if expired_by_time {
                    TrimReason::Time
                } else if over_size_cap {
                    TrimReason::Size
                } else {
                    TrimReason::DiskPressure
                };
            }
        } else {
            remaining.push(entry);
        }
    }

    let oldest = remaining.first();
    let oldest_time_us = oldest.map(|e| e.time_us);
    let oldest_commit_seq = oldest.map(|e| e.commit_seq);

    if removed > 0 {
        let mut info = directory::history_trim_info(&*dir)?.unwrap_or_default();
        info.reason = reason;
        info.oldest_time_us = oldest_time_us.unwrap_or(0);
        info.oldest_commit_seq = oldest_commit_seq.map_or(0, |s| s.0);
        info.trimmed_count = info.trimmed_count.saturating_add(removed);
        directory::store_history_trim_info(dir, &info)?;
    } else if disk_pressure && floor_protected > 0 {
        warnings.push("history trim stopped at the 10-minute floor despite disk pressure".to_string());
    }

    Ok(TrimHistoryReport {
        removed_entries: removed,
        remaining_entries: remaining.len() as u64,
        reason,
        oldest_time_us,
        oldest_commit_seq,
        floor_protected_entries: floor_protected,
        warnings,
    })
}

/// Emergency `history purge --before T`: deletes entries strictly older than `before_time_us`,
/// bypassing the 10-minute floor/grace time for secrets and emergencies, returning an explicit
/// warning message.
pub fn purge_history_before(
    dir: &mut dyn KvWrite,
    branch: Option<&BranchId>,
    before_time_us: u64,
    now_us: u64,
) -> Result<PurgeHistoryReport> {
    let target_branches: Vec<BranchId> = match branch {
        Some(id) => vec![*id],
        None => directory::list(&*dir, true)?.into_iter().map(|b| b.id).collect(),
    };
    let floor_cutoff = now_us.saturating_sub(HISTORY_FLOOR_US);
    let mut removed = 0u64;
    let mut bypassed_floor = false;
    let mut oldest_remaining: Option<(u64, u64)> = None;

    for bid in target_branches {
        let entries = directory::list_history(&*dir, &bid)?;
        let last_seq = entries.last().map(|e| e.commit_seq);
        for entry in entries {
            // Keep the branch's current head entry so its head remains indexed.
            if entry.time_us < before_time_us && Some(entry.commit_seq) != last_seq {
                if entry.time_us >= floor_cutoff {
                    bypassed_floor = true;
                }
                directory::delete_history_entry(dir, &entry.branch, entry.commit_seq)?;
                removed += 1;
            } else {
                let cur = (entry.time_us, entry.commit_seq.0);
                oldest_remaining = Some(match oldest_remaining {
                    Some(prev) => prev.min(cur),
                    None => cur,
                });
            }
        }
    }

    let warning = if bypassed_floor {
        format!(
            "WARNING: emergency history purge before {} bypassed the 10-minute floor/grace period ({removed} entries removed)",
            format_unix_us_rfc3339(before_time_us)
        )
    } else {
        format!(
            "WARNING: history purge before {} permanently removes recovery points ({removed} entries removed)",
            format_unix_us_rfc3339(before_time_us)
        )
    };

    let mut info = directory::history_trim_info(&*dir)?.unwrap_or_default();
    info.reason = TrimReason::Purge;
    info.purged_before_us = info.purged_before_us.max(before_time_us);
    info.oldest_time_us = oldest_remaining.map_or(0, |x| x.0);
    info.oldest_commit_seq = oldest_remaining.map_or(0, |x| x.1);
    info.trimmed_count = info.trimmed_count.saturating_add(removed);
    directory::store_history_trim_info(dir, &info)?;

    Ok(PurgeHistoryReport {
        removed_entries: removed,
        before_time_us,
        bypassed_floor,
        warning,
    })
}

// CONTRACT
/// Outcome of a reset.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ResetReport {
    pub branch: BranchRecord,
    pub previous_root: PageId,
    pub new_root: PageId,
    /// Label of the recovery snapshot that now holds `previous_root`, if requested.
    pub recovery_snapshot: Option<String>,
}

/// Snapshot the branch's current `data_root` under `label` (kind `User`).
/// Errors: resolve (active only); invalid label → 42602 `invalid snapshot name`; label exists on
/// the branch → `error::snapshot_exists(branch, label)`; `snapshots.len() >=
/// MAX_SNAPSHOTS_PER_BRANCH` → `error::too_many_snapshots`. Appends
/// `NamedSnapshot { label, root: data_root, created_seq: ctx.commit_seq, created_unix_ms: now,
/// kind: User, fork: the branch's fork point }`, `updated_unix_ms = now`, stores the record.
/// Generation unchanged.
pub fn create_snapshot(dir: &mut dyn KvWrite, ctx: &OpCtx, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
    let mut rec = directory::resolve(&*dir, branch)?;
    name::validate_snapshot_label(label)?;
    check_snapshot_slot(&rec, label)?;
    let snap = NamedSnapshot {
        label: label.to_string(),
        root: rec.data_root,
        created_seq: ctx.commit_seq,
        created_unix_ms: ctx.now_unix_ms,
        kind: SnapshotKind::User,
        fork: rec.known_fork(),
    };
    rec.snapshots.push(snap.clone());
    rec.updated_unix_ms = ctx.now_unix_ms;
    directory::store_record(dir, &rec)?;
    Ok(snap)
}

/// Remove a named snapshot (any kind). Absent → `error::snapshot_not_found`. Returns it.
/// Stamps `updated_unix_ms = now` on the record; generation unchanged.
pub fn drop_snapshot(dir: &mut dyn KvWrite, ctx: &OpCtx, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
    let mut rec = directory::resolve(&*dir, branch)?;
    let Some(pos) = rec.snapshots.iter().position(|s| s.label == label) else {
        return Err(error::snapshot_not_found(&rec.name, label));
    };
    let removed = rec.snapshots.remove(pos);
    rec.updated_unix_ms = ctx.now_unix_ms;
    directory::store_record(dir, &rec)?;
    Ok(removed)
}

/// Reset `branch` to `target`:
/// - `Snapshot(label)` → that snapshot of the SAME branch (absent → `snapshot_not_found`);
///   extra databases unchanged.
/// - `Branch(other)` → other's current `data_root` and `extra_databases` (resolving `other` to
///   the same branch is allowed and only bumps the generation).
/// - `Parent` → parent's current head; no parent / parent deleted → 55000
///   `branch "<name>" has no parent` / `parent of branch "<name>" has been deleted`.
///   If `opts.recovery_snapshot = Some(l)`: validate `l`, it must not already exist
///   (`snapshot_exists`), limit check, and append `NamedSnapshot{label: l, root: previous data_root,
/// kind: ResetRecovery, created_seq: ctx.commit_seq, ..}` BEFORE switching roots.
///   Then: `data_root = new_root`, `head_seq = ctx.commit_seq`, `generation += 1`,
///   `updated_unix_ms = now`; store. Parent pointer is unchanged.
///
/// Fork point (only for a branch with a parent): "since the fork" must keep meaning "changed by this
/// branch", so it moves whenever the branch takes over someone else's state. `Branch` and `Parent`
/// set it to the state taken over; `ForkPoint` keeps it; `Snapshot` brings back the one the snapshot was taken under, and
/// an `Inherited` snapshot (the source's state, not this branch's) is itself the new fork point.
/// Active-session checks and in-memory cache invalidation (sequences, id allocators) are done by
/// pgarbor-core's `Engine::reset_branch` around this call.
pub fn reset(
    dir: &mut dyn KvWrite,
    ctx: &OpCtx,
    branch: &BranchRef,
    target: &ResetTarget,
    opts: &ResetOptions,
) -> Result<ResetReport> {
    // Everything that can fail is evaluated before the first write.
    let mut rec = directory::resolve(&*dir, branch)?;
    directory::require_no_prepared(&*dir, &rec.id, &rec.name)?;
    let previous_fork = rec.known_fork();
    let (new_root, new_extra, new_fork) = resolve_target(&*dir, ctx, &rec, target)?;
    let recovery_label = match opts.recovery_snapshot.as_deref() {
        Some(label) => {
            name::validate_snapshot_label(label)?;
            check_snapshot_slot(&rec, label)?;
            Some(label)
        }
        None => None,
    };
    let generation = rec.generation.checked_add(1).ok_or_else(|| PgError::internal("branch generation overflow"))?;

    let previous_root = rec.data_root;
    // Backfill snapshots created by an older version before moving the branch's fork point,
    // otherwise their fallback in `resolve_target` (`f.seq <= snap.created_seq`) strands them.
    if let Some(prev) = &previous_fork
        && new_fork.as_ref() != Some(prev)
    {
        for snap in &mut rec.snapshots {
            if snap.kind != SnapshotKind::Inherited && snap.fork.is_none() && prev.seq <= snap.created_seq {
                snap.fork = Some(prev.clone());
            }
        }
    }
    if let Some(label) = recovery_label {
        rec.snapshots.push(NamedSnapshot {
            label: label.to_string(),
            root: previous_root,
            created_seq: ctx.commit_seq,
            created_unix_ms: ctx.now_unix_ms,
            kind: SnapshotKind::ResetRecovery,
            fork: previous_fork,
        });
    }
    rec.fork = new_fork;
    rec.data_root = new_root;
    if let Some(extra) = new_extra {
        rec.extra_databases = extra;
    }
    rec.head_seq = ctx.commit_seq;
    rec.generation = generation;
    rec.updated_unix_ms = ctx.now_unix_ms;

    directory::store_record(dir, &rec)?;
    Ok(ResetReport {
        branch: rec,
        previous_root,
        new_root,
        recovery_snapshot: recovery_label.map(str::to_string),
    })
}

/// Shared check for a snapshot label being added to `rec`: the label must be unused and the
/// per-branch limit must not be reached. The label itself is validated by the caller.
fn check_snapshot_slot(rec: &BranchRecord, label: &str) -> Result<()> {
    if rec.snapshot(label).is_some() {
        return Err(error::snapshot_exists(&rec.name, label));
    }
    if rec.snapshots.len() >= MAX_SNAPSHOTS_PER_BRANCH {
        return Err(error::too_many_snapshots(&rec.name, MAX_SNAPSHOTS_PER_BRANCH));
    }
    Ok(())
}

/// Root, (optionally) extra databases and fork point a reset takes from `target`. `None` extra
/// databases means "keep the branch's own". Read-only: called before any write.
fn resolve_target(
    dir: &dyn KvRead,
    ctx: &OpCtx,
    rec: &BranchRecord,
    target: &ResetTarget,
) -> Result<(PageId, Option<Vec<DatabaseRoot>>, Option<ForkPoint>)> {
    // The branch starts over from `root`, which belongs to `source`. A branch without a parent has
    // no fork point, whatever it is reset to.
    let forked_from = |source: BranchId, root: PageId, databases: &[DatabaseRoot]| {
        rec.parent.map(|_| ForkPoint {
            source,
            seq: ctx.commit_seq,
            unix_ms: ctx.now_unix_ms,
            base: ForkBase::Retained { root, databases: databases.to_vec() },
        })
    };
    let from_branch = |src: BranchRecord| {
        let fork = forked_from(src.id, src.data_root, &src.extra_databases);
        (src.data_root, Some(src.extra_databases), fork)
    };
    match target {
        ResetTarget::Snapshot(label) => {
            let snap = rec.snapshot(label).ok_or_else(|| error::snapshot_not_found(&rec.name, label))?;
            let fork = match (snap.kind, rec.parent) {
                (SnapshotKind::Inherited, Some(parent)) => forked_from(parent, snap.root, &rec.extra_databases),
                _ if snap.fork.is_some() => snap.fork.clone(),
                // Taken by an older version. The current fork point applies if it is the older of the two.
                _ => rec.known_fork().filter(|f| f.seq <= snap.created_seq),
            };
            Ok((snap.root, None, fork))
        }
        ResetTarget::Branch(other) => {
            let src = directory::resolve(dir, other)?;
            if src.id == rec.id {
                return Ok((rec.data_root, None, rec.known_fork()));
            }
            Ok(from_branch(src))
        }
        ResetTarget::ForkPoint => {
            let (fork, root, databases) = retained_fork(rec)?;
            Ok((root, Some(databases), Some(fork)))
        }
        ResetTarget::Parent => {
            let Some(parent_id) = rec.parent.as_ref() else {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("branch \"{}\" has no parent", rec.name),
                ));
            };
            match directory::load_record(dir, parent_id)? {
                Some(parent) if parent.is_active() => Ok(from_branch(parent)),
                _ => Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("parent of branch \"{}\" has been deleted", rec.name),
                )),
            }
        }
    }
}

/// What [`diff_roots`] measures a branch against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffBase {
    /// The state the branch was forked (or last reset) from.
    ForkPoint,
    /// The head of another branch.
    Branch(BranchRef),
    /// A named snapshot of the branch itself.
    Snapshot(String),
}

/// The two "postgres" database trees of a diff, both readable through `snapshot`.
pub struct DiffRoots {
    pub snapshot: Snapshot,
    /// Name of the branch whose head is compared.
    pub branch: String,
    pub head_root: PageId,
    pub head_seq: CommitSeq,
    pub base_root: PageId,
    /// Commit the base state belongs to.
    pub base_seq: CommitSeq,
    /// Additional logical database roots on the head side (excluding `postgres`).
    pub head_extra_databases: Vec<DatabaseRoot>,
    /// Additional logical database roots on the base side (excluding `postgres`).
    pub base_extra_databases: Vec<DatabaseRoot>,
}

/// Resolve both sides of a diff of `branch` in one snapshot, so that concurrent commits and branch
/// operations cannot mix two states.
pub(crate) fn diff_roots(snapshot: Snapshot, branch: &BranchRef, base: &DiffBase) -> Result<DiffRoots> {
    let dir = snapshot.directory();
    let rec = directory::resolve(&dir, branch)?;
    let head_extra_databases = rec.extra_databases.clone();
    let (base_root, base_seq, base_extra_databases) = match base {
        DiffBase::ForkPoint => {
            let (fork, root, databases) = retained_fork(&rec)?;
            (root, fork.seq, databases)
        }
        DiffBase::Branch(other) => {
            let other = directory::resolve(&dir, other)?;
            (other.data_root, other.head_seq, other.extra_databases.clone())
        }
        DiffBase::Snapshot(label) => {
            let snap = rec.snapshot(label).ok_or_else(|| error::snapshot_not_found(&rec.name, label))?;
            if !rec.extra_databases.is_empty() {
                return Err(PgError::unimplemented(
                    "BR-06",
                    "comparing branches with several databases against a snapshot",
                ));
            }
            (snap.root, snap.created_seq, Vec::new())
        }
    };
    drop(dir);
    Ok(DiffRoots {
        head_root: rec.data_root,
        head_seq: rec.head_seq,
        branch: rec.name,
        base_root,
        base_seq,
        head_extra_databases,
        base_extra_databases,
        snapshot,
    })
}

/// The fork point of `rec` with the roots it keeps, or 55000 saying why there is none to read.
pub(crate) fn retained_fork(rec: &BranchRecord) -> Result<(ForkPoint, PageId, Vec<DatabaseRoot>)> {
    let fork = match rec.fork_status() {
        ForkStatus::Recorded(fork) => fork,
        ForkStatus::NoParent => return Err(error::no_fork_point(&rec.name)),
        ForkStatus::NotRecorded => return Err(error::fork_not_recorded(&rec.name)),
    };
    match &fork.base {
        ForkBase::Retained { root, databases } => {
            let (root, databases) = (*root, databases.clone());
            Ok((fork, root, databases))
        }
        ForkBase::Released { .. } => Err(error::fork_released(&rec.name)),
    }
}
