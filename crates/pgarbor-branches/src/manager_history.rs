//! Port assignment, role authorization, expiry sweep, history/time-travel (`create_at`/`reset_at`),
//! space, compaction, verification, handle writing, detach, and export methods for [`BranchManager`].
//! Split from `manager.rs`.

use super::{BranchManager, HistoryPoint, SweepReport, META_DX_PREFIX};
use crate::detach::{self, DetachReport};
use crate::directory;
use crate::error;
use crate::export;
use crate::handle::{self, HandleFile};
use crate::history::{self, ResetReport};
use crate::keys;
use crate::name;
use crate::ops::{self, OpCtx};
use crate::options::*;
use crate::record::{BranchRecord, DatabaseRoot, ForkBase, ForkPoint};
use crate::resolver::BranchRootResolver;
use crate::space::{self, BranchSpace};
use pgarbor_common::{BranchId, PgError, Result, SqlState};
use pgarbor_storage::format::superblock::now_unix_ms;
use pgarbor_storage::{CompactOptions, CompactReport, DoctorReport, SpaceReport, VerifyLevel};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

impl BranchManager {
    /// Return the stable recorded listener port for `id`, if one was assigned.
    pub fn branch_port(&self, id: &BranchId) -> Result<Option<u16>> {
        let ports = Self::load_ports_kv(&self.snapshot().directory())?;
        Ok(ports.get(&id.to_hyphenated()).copied())
    }

    /// Return all recorded branch-id -> port mappings.
    pub fn all_branch_ports(&self) -> Result<BTreeMap<String, u16>> {
        Self::load_ports_kv(&self.snapshot().directory())
    }

    /// Assign and persist a stable listener port for `id` within `range`. Reuses the recorded port
    /// when present and in range; otherwise selects the lowest port not assigned to another branch
    /// and for which `is_occupied(port)` is false.
    pub fn assign_branch_port(
        &self,
        id: &BranchId,
        range: BranchPortRange,
        is_occupied: impl Fn(u16) -> bool,
    ) -> Result<u16> {
        self.write(|dir, _| {
            let _ = directory::resolve(&*dir, &BranchRef::Id(*id))?;
            let mut ports = Self::load_ports_kv(&*dir)?;
            let key = id.to_hyphenated();
            if let Some(&existing) = ports.get(&key)
                && range.contains(existing)
            {
                return Ok(existing);
            }
            let used: BTreeSet<u16> = ports
                .iter()
                .filter(|(k, _)| *k != &key)
                .map(|(_, &p)| p)
                .collect();
            let chosen = range
                .iter()
                .find(|p| !used.contains(p) && !is_occupied(*p))
                .ok_or_else(|| {
                    PgError::new(
                        SqlState(*b"53400"),
                        format!("no available port in branch port range {range}"),
                    )
                })?;
            ports.insert(key, chosen);
            Self::store_ports_kv(dir, &ports)?;
            let mut meta = Self::load_dx_meta_kv(&*dir, id)?;
            meta.port = Some(chosen);
            Self::store_dx_meta_kv(dir, id, &meta)?;
            Ok(chosen)
        })
        .map(|(p, _)| p)
    }

    /// Remove any recorded listener port for `id`.
    pub fn release_branch_port(&self, id: &BranchId) -> Result<Option<u16>> {
        self.write(|dir, _| {
            let mut ports = Self::load_ports_kv(&*dir)?;
            let removed = ports.remove(&id.to_hyphenated());
            if removed.is_some() {
                Self::store_ports_kv(dir, &ports)?;
            }
            let mut meta = Self::load_dx_meta_kv(&*dir, id)?;
            if meta.port.take().is_some() {
                Self::store_dx_meta_kv(dir, id, &meta)?;
            }
            Ok(removed)
        })
        .map(|(p, _)| p)
    }

    /// Record the role OIDs inherited when a branch was forked so auth routes them to the default branch.
    pub fn mark_inherited_roles(&self, branch: &BranchRef, role_oids: Vec<u32>) -> Result<BranchDxMeta> {
        self.write(|dir, _| {
            let rec = directory::resolve(&*dir, branch)?;
            let mut meta = Self::load_dx_meta_kv(&*dir, &rec.id)?;
            let mut set: BTreeSet<u32> = meta.inherited_role_oids.into_iter().collect();
            set.extend(role_oids);
            meta.inherited_role_oids = set.into_iter().collect();
            Self::store_dx_meta_kv(dir, &rec.id, &meta)?;
            Ok(meta)
        })
        .map(|(m, _)| m)
    }

    /// Mark whether a branch was created from a past point and whether non-superusers may connect.
    pub fn set_past_branch_access(
        &self,
        branch: &BranchRef,
        from_past: bool,
        open_to_roles: bool,
    ) -> Result<BranchDxMeta> {
        self.write(|dir, _| {
            let rec = directory::resolve(&*dir, branch)?;
            let mut meta = Self::load_dx_meta_kv(&*dir, &rec.id)?;
            meta.from_past = from_past;
            meta.open_to_roles = open_to_roles;
            Self::store_dx_meta_kv(dir, &rec.id, &meta)?;
            Ok(meta)
        })
        .map(|(m, _)| m)
    }

    /// Enforce B2 branch authentication rules:
    /// - Past-time branches admit only superusers of the default branch unless `open_to_roles`.
    /// - Roles inherited from the fork (`inherited_role_oids`) authenticate against the default
    ///   branch's current record; branch-local roles authenticate on the branch itself.
    pub fn authorize_branch_role(
        &self,
        branch: &BranchId,
        role_oid: Option<u32>,
        is_default_superuser: bool,
    ) -> Result<BranchRoleSource> {
        let snap = self.snapshot();
        let dir = snap.directory();
        let rec = directory::resolve(&dir, &BranchRef::Id(*branch))?;
        let meta = Self::load_dx_meta_kv(&dir, branch)?;
        if meta.from_past && !meta.open_to_roles && !is_default_superuser {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!(
                    "past-time branch \"{}\" admits only superusers of the default branch",
                    rec.name
                ),
            )
            .with_hint("Recreate the branch with --open-to-roles to allow other roles."));
        }
        if directory::default_branch(&dir)? == Some(*branch) {
            return Ok(BranchRoleSource::BranchLocal);
        }
        if let Some(oid) = role_oid
            && meta.inherited_role_oids.binary_search(&oid).is_ok()
        {
            return Ok(BranchRoleSource::DefaultBranch);
        }
        Ok(BranchRoleSource::BranchLocal)
    }

    /// Set expiry (Unix ms) and ephemeral flag for `branch`.
    pub fn set_expiry(
        &self,
        branch: &BranchRef,
        expires_unix_ms: Option<u64>,
        ephemeral: bool,
    ) -> Result<BranchDxMeta> {
        self.write(|dir, _| {
            let rec = directory::resolve(&*dir, branch)?;
            let mut meta = Self::load_dx_meta_kv(&*dir, &rec.id)?;
            meta.expires_unix_ms = expires_unix_ms;
            meta.ephemeral = ephemeral;
            Self::store_dx_meta_kv(dir, &rec.id, &meta)?;
            Ok(meta)
        })
        .map(|(m, _)| m)
    }

    /// Sweep expired branches using [`DEFAULT_HISTORY_WINDOW_MS`].
    pub fn sweep_expired(
        &self,
        now_unix_ms: u64,
        has_active_sessions: impl Fn(&BranchId) -> bool,
    ) -> Result<SweepReport> {
        self.sweep_expired_with_window(now_unix_ms, DEFAULT_HISTORY_WINDOW_MS, has_active_sessions)
    }

    /// Soft-delete expired active branches (never default, protected, with active sessions, or
    /// with active children) and purge expired deleted tombstones once `history_window_ms` has
    /// elapsed, releasing any recorded listener ports.
    pub fn sweep_expired_with_window(
        &self,
        now_unix_ms: u64,
        history_window_ms: u64,
        has_active_sessions: impl Fn(&BranchId) -> bool,
    ) -> Result<SweepReport> {
        self.write(|dir, ctx| {
            let default_id = directory::default_branch(&*dir)?;
            let all = directory::list(&*dir, true)?;
            let active_parents: BTreeSet<BranchId> = all
                .iter()
                .filter(|r| r.is_active())
                .filter_map(|r| r.parent)
                .collect();
            let mut ports = Self::load_ports_kv(&*dir)?;
            let mut ports_changed = false;
            let mut report = SweepReport::default();

            for rec in &all {
                let mut meta = Self::load_dx_meta_kv(&*dir, &rec.id)?;
                if rec.is_active() {
                    let Some(expires) = meta.expires_unix_ms else { continue };
                    if expires > now_unix_ms {
                        continue;
                    }
                    if default_id == Some(rec.id) {
                        report.skipped.push((rec.name.clone(), "default branch".to_string()));
                        continue;
                    }
                    if meta.protected == Some(true) {
                        report.skipped.push((rec.name.clone(), "protected branch".to_string()));
                        continue;
                    }
                    if has_active_sessions(&rec.id) {
                        report.skipped.push((rec.name.clone(), "active sessions".to_string()));
                        continue;
                    }
                    if active_parents.contains(&rec.id) {
                        report.skipped.push((rec.name.clone(), "has child branches".to_string()));
                        continue;
                    }
                    let op_ctx = OpCtx { commit_seq: ctx.commit_seq, now_unix_ms };
                    ops::delete(dir, &op_ctx, &BranchRef::Id(rec.id), &DeleteOptions { retain: true, allow_default: false })?;
                    meta.purge_after_unix_ms = Some(now_unix_ms.saturating_add(history_window_ms));
                    if meta.port.take().is_some() {
                        ports.remove(&rec.id.to_hyphenated());
                        ports_changed = true;
                    }
                    Self::store_dx_meta_kv(dir, &rec.id, &meta)?;
                    report.deleted.push(rec.name.clone());
                } else if let Some(purge_after) = meta.purge_after_unix_ms {
                    if purge_after > now_unix_ms {
                        continue;
                    }
                    if active_parents.contains(&rec.id) {
                        report.skipped.push((rec.name.clone(), "has child branches".to_string()));
                        continue;
                    }
                    ops::purge_deleted(dir, ctx, &PurgeFilter::Id(rec.id))?;
                    let dx_key = keys::meta_key(&format!("{META_DX_PREFIX}{}", rec.id.to_hyphenated()));
                    dir.delete(&dx_key)?;
                    if ports.remove(&rec.id.to_hyphenated()).is_some() {
                        ports_changed = true;
                    }
                    report.purged.push(rec.name.clone());
                }
            }
            if ports_changed {
                Self::store_ports_kv(dir, &ports)?;
            }
            Ok(report)
        })
        .map(|(r, _)| r)
    }

    /// Record an explicit history point for `branch` in the canonical `H<branch_id><seq_BE>`
    /// index so `BranchRootResolver` traces and remaps its `PageId` roots during compaction and
    /// reclaim.
    pub fn record_history_point(&self, branch: &BranchRef, point: HistoryPoint) -> Result<()> {
        self.write(|dir, _| {
            let rec = directory::resolve(&*dir, branch)?;
            let mut extra_databases: Vec<DatabaseRoot> = point
                .extra_databases
                .into_iter()
                .map(|(db_oid, root)| DatabaseRoot { db_oid, root })
                .collect();
            extra_databases.sort_by_key(|d| d.db_oid);
            extra_databases.dedup_by_key(|d| d.db_oid);
            let entry = history::HistoryEntry {
                branch: rec.id,
                commit_seq: point.commit_seq,
                time_us: u64::try_from(point.time_unix_us).unwrap_or(0),
                data_root: point.data_root,
                extra_databases,
            };
            directory::store_history_entry(dir, &entry)
        })
        .map(|_| ())
    }

    /// List known history points for `branch`, oldest first. Combines canonical `H<branch_id>*`
    /// entries with the branch's retained fork point, named snapshots, and current head.
    pub fn history_points(&self, branch: &BranchRef) -> Result<Vec<HistoryPoint>> {
        let snap = self.snapshot();
        let dir = snap.directory();
        let rec = directory::resolve(&dir, branch)?;
        Self::history_points_kv(&dir, &rec)
    }

    /// Resolve `--at <timestamp|LSN>` to the last recorded point at or before `target`.
    /// Outside the recorded window is an error naming the oldest point (never a nearest match).
    pub fn resolve_at(&self, branch: &BranchRef, target: &AtTarget) -> Result<HistoryPoint> {
        let snap = self.snapshot();
        let dir = snap.directory();
        Self::resolve_at_kv(&dir, branch, target)
    }

    /// Create a new branch from `from` at `target` (`--at <timestamp|LSN>`).
    /// Marks the new branch `from_past = true` and `open_to_roles` so non-superusers are refused
    /// unless `--open-to-roles` was requested. Resolves `target` inside the writer transaction to
    /// prevent TOCTOU races against concurrent trimming or compaction.
    pub fn create_at(
        &self,
        name: &str,
        from: &BranchRef,
        target: &AtTarget,
        open_to_roles: bool,
    ) -> Result<BranchRecord> {
        self.write(|dir, ctx| {
            name::validate_branch_name(name)?;
            if directory::lookup_name(&*dir, name)?.is_some() {
                return Err(error::branch_exists(name));
            }
            let src = directory::resolve(&*dir, from)?;
            let point = Self::resolve_at_kv(&*dir, from, target)?;
            let id = ops::new_branch_id();
            let mut rec = BranchRecord::new_active(
                id,
                name,
                Some(src.id),
                point.data_root,
                ctx.commit_seq,
                ctx.now_unix_ms,
            );
            let extra_dbs: Vec<DatabaseRoot> = point
                .extra_databases
                .iter()
                .map(|&(db_oid, root)| DatabaseRoot { db_oid, root })
                .collect();
            rec.extra_databases = extra_dbs.clone();
            rec.fork = Some(ForkPoint {
                source: src.id,
                seq: point.commit_seq,
                unix_ms: u64::try_from(point.time_unix_us / 1000).unwrap_or(0),
                base: ForkBase::Retained {
                    root: point.data_root,
                    databases: extra_dbs,
                },
            });
            directory::store_record(dir, &rec)?;
            directory::store_name(dir, name, &id)?;
            let meta = BranchDxMeta {
                from_past: true,
                open_to_roles,
                ..BranchDxMeta::default()
            };
            Self::store_dx_meta_kv(dir, &id, &meta)?;
            Ok(rec)
        })
        .map(|(r, _)| r)
    }

    /// Reset `branch` to `target` (`--at <timestamp|LSN>`), preserving the old head as an active
    /// undo branch named `undo_branch_name` in the same atomic commit. Resolves `target` inside
    /// the writer transaction to prevent TOCTOU races against concurrent trimming or compaction.
    pub fn reset_at(
        &self,
        branch: &BranchRef,
        target: &AtTarget,
        undo_branch_name: &str,
        allow_protected: bool,
    ) -> Result<(ResetReport, BranchRecord)> {
        self.write(|dir, ctx| {
            let mut rec = directory::resolve(&*dir, branch)?;
            if !allow_protected && Self::is_protected_kv(&*dir, &rec.id)? {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("cannot reset protected branch \"{}\"", rec.name),
                )
                .with_hint(format!(
                    "Unprotect it first with: pgarbor branch unprotect {}.",
                    rec.name
                )));
            }
            directory::require_no_prepared(&*dir, &rec.id, &rec.name)?;
            name::validate_branch_name(undo_branch_name)?;
            if directory::lookup_name(&*dir, undo_branch_name)?.is_some() {
                return Err(error::branch_exists(undo_branch_name));
            }
            let point = Self::resolve_at_kv(&*dir, branch, target)?;
            let generation = rec
                .generation
                .checked_add(1)
                .ok_or_else(|| PgError::internal("branch generation overflow"))?;
            let previous_root = rec.data_root;
            let undo_id = ops::new_branch_id();
            let mut undo_rec = BranchRecord::new_active(
                undo_id,
                undo_branch_name,
                Some(rec.id),
                previous_root,
                ctx.commit_seq,
                ctx.now_unix_ms,
            );
            undo_rec.extra_databases = rec.extra_databases.clone();
            undo_rec.fork = Some(ForkPoint {
                source: rec.id,
                seq: ctx.commit_seq,
                unix_ms: ctx.now_unix_ms,
                base: ForkBase::Retained {
                    root: previous_root,
                    databases: rec.extra_databases.clone(),
                },
            });
            rec.data_root = point.data_root;
            rec.extra_databases = point
                .extra_databases
                .iter()
                .map(|&(db_oid, root)| DatabaseRoot { db_oid, root })
                .collect();
            rec.head_seq = ctx.commit_seq;
            rec.generation = generation;
            rec.updated_unix_ms = ctx.now_unix_ms;
            directory::store_record(dir, &rec)?;
            directory::store_record(dir, &undo_rec)?;
            directory::store_name(dir, undo_branch_name, &undo_id)?;
            Ok((
                ResetReport {
                    branch: rec,
                    previous_root,
                    new_root: point.data_root,
                    recovery_snapshot: None,
                },
                undo_rec,
            ))
        })
        .map(|(v, _)| v)
    }

    pub fn space(&self) -> Result<(Vec<BranchSpace>, SpaceReport)> {
        space::branch_space(&self.container)
    }

    /// Compact with the branch resolver (keeps every live branch/snapshot root, BRANCH-12).
    pub fn compact(&self, opts: &CompactOptions) -> Result<CompactReport> {
        self.container.compact(&BranchRootResolver, opts)
    }

    pub fn verify(&self, level: VerifyLevel) -> Result<DoctorReport> {
        self.container.verify(&BranchRootResolver, level)
    }

    /// Write a `.pgabranch` handle for an active branch of this container.
    pub fn write_handle(&self, branch: &BranchRef, handle_path: &Path, opts: &HandleOptions) -> Result<HandleFile> {
        let rec = self.get(branch)?;
        handle::write_handle(
            self.container.vfs().as_ref(),
            handle_path,
            self.container.path(),
            self.container.db_uuid(),
            &rec,
            now_unix_ms(),
            opts,
        )
    }

    pub fn detach(&self, branch: &BranchRef, dest: &Path, opts: &DetachOptions) -> Result<DetachReport> {
        detach::detach_branch(&self.container, branch, dest, opts)
    }

    pub fn export(&self, branch: &BranchRef, dest: &Path, opts: &DetachOptions) -> Result<DetachReport> {
        export::export_branch(&self.container, branch, dest, opts)
    }
}
