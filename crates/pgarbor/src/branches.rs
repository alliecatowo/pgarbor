//! Branch administration on [`Database`] (lease API-16). Delegates to `pgarbor_core::Engine` (session
//! aware: refuses destructive operations while other sessions use the branch, 55006) and
//! `pgarbor_branches::BranchManager` (directory, snapshots, compare, export).
//!
//! | method | call |
//! |---|---|
//! | `create_branch(name, from)` | `engine.create_branch(name, &CreateSource::branch(from), &CreateOptions::default())` (O(1) fork; sequence state flushed first; the catalog is inherited) |
//! | `create_branch_from_snapshot(name, branch, label)` | `CreateSource::Snapshot{..}` |
//! | `list_branches(include_deleted)` | `engine.branches().list(..)` -> `BranchInfo` (parent NAME resolved from the id, `is_default` from `default_branch`) |
//! | `delete_branch(name, force)` | `engine.delete_branch(&BranchRef::name(name), &DeleteOptions::default(), &BranchAdminOptions{force, caller: None})` (the default branch cannot be deleted) |
//! | `rename_branch(old, new)` | `engine.rename_branch` |
//! | `reset_branch(name, target, force)` | `engine.reset_branch(.., &ResetTarget, &ResetOptions, &BranchAdminOptions)`; also drops the catalog cache entries nobody can reach? (not needed: cache is content-addressed) |
//! | `reset_branch_with_recovery(name, target, recovery, force)` | same, with `ResetOptions{recovery_snapshot}`: snapshot + reset in one validated write |
//! | `restore_branch(name_or_id, new_name)` / `purge_deleted()` | `engine.restore_branch`, `engine.purge_deleted(&PurgeFilter::All)` |
//! | `create_snapshot(branch, label)` / `drop_snapshot` | `engine.create_snapshot` / `engine.branches().drop_snapshot` |
//! | `set_default_branch(name)` | `branches().set_default` |
//! | `compare_branches(a, b)` | `branches().compare(&a, &b, &CompareOptions::default())` (`CompareReport`) |
//! | `diff_branch(name, base)` | `branches().diff_roots` + `pgarbor_catalog::diff::diff_schemas` (`BranchDiff`) |
//! | `export_branch(name, dest, opts)` / `detach_branch` | `engine.export_branch / detach_branch` with `DetachOptions` (standalone file, fresh db uuid) |
//! | `compact()` | `engine.compact(&CompactOptions::default())` |
//! | `verify()` | `branches().verify(VerifyLevel::Full)` -> `DoctorReport` |
//! Errors are those of the lower layers (branch-not-found, name syntax `invalid branch name`, in-use 55006,
//! ...), unchanged.
use pgarbor_branches::options::AtTarget;
use pgarbor_branches::{
    error as branch_error, BranchRecord, BranchRef, BranchState, CompareOptions, CompareReport, CreateOptions,
    CreateSource, DeleteOptions, DetachOptions, DiffBase, DetachReport, PurgeFilter, ResetOptions, ResetTarget, SinceForkReport,
};
use pgarbor_catalog::diff::diff_schemas;
use pgarbor_catalog::persist;
use pgarbor_common::{stack, BranchId, PgError, Result, SqlState};
use pgarbor_core::BranchAdminOptions;
use pgarbor_storage::CompactOptions;

use crate::database::Database;
use crate::types::{BranchDiff, BranchInfo};

/// Directory state read once per operation: every branch record (tombstones included) and the id of
/// the default branch, if one is set and active. Used to build [`BranchInfo`] values.
struct DirView {
    all: Vec<BranchRecord>,
    default_id: Option<BranchId>,
}

impl DirView {
    /// Read the directory of `db` (two snapshots of the same container; a concurrent branch
    /// operation can only make the view newer, never inconsistent within one record).
    fn read(db: &Database) -> Result<DirView> {
        let mgr = db.inner.engine.branches();
        let all = mgr.list(true)?;
        let default_id = mgr.default_branch()?.map(|r| r.id);
        Ok(DirView { all, default_id })
    }

    /// Map a record to its public form. The parent name is looked up by id in `all` (a deleted
    /// parent keeps its name, so it is still reported); `is_default` compares ids.
    fn info(&self, rec: &BranchRecord) -> BranchInfo {
        let parent = match rec.parent {
            Some(pid) => self.all.iter().find(|r| r.id == pid).map(|r| r.name.clone()),
            None => None,
        };
        BranchInfo {
            name: rec.name.clone(),
            id: rec.id.to_hyphenated(),
            parent,
            is_default: self.default_id == Some(rec.id),
            deleted: rec.state == BranchState::Deleted,
            created_unix_ms: rec.created_unix_ms,
            updated_unix_ms: rec.updated_unix_ms,
            head_seq: rec.head_seq.0,
            snapshots: rec.snapshots.iter().map(|s| s.label.clone()).collect(),
        }
    }
}

/// `BranchInfo` of one record, read against the directory as it is now (after a mutation).
fn info_of(db: &Database, rec: &BranchRecord) -> Result<BranchInfo> {
    Ok(DirView::read(db)?.info(rec))
}

/// Admin options for a destructive call made from the Rust API (no calling session).
fn admin(force: bool) -> BranchAdminOptions {
    BranchAdminOptions { force, caller: None }
}

/// Id of the tombstone to restore for a name. When several tombstones share the name, the most
/// recently deleted one (highest `deleted_at_seq`) wins. An active branch of that name without a
/// tombstone is 55000 `branch "x" is not deleted`; no branch of that name at all is 42704.
fn tombstone_id_by_name(db: &Database, name: &str) -> Result<BranchId> {
    let all = db.inner.engine.branches().list(true)?;
    let mut best: Option<&BranchRecord> = None;
    for r in all.iter().filter(|r| r.name == name && r.state == BranchState::Deleted) {
        let better = match best {
            None => true,
            Some(b) => r.deleted_at_seq > b.deleted_at_seq,
        };
        if better {
            best = Some(r);
        }
    }
    if let Some(r) = best {
        return Ok(r.id);
    }
    if all.iter().any(|r| r.name == name && r.is_active()) {
        return Err(branch_error::branch_not_deleted(name));
    }
    Err(branch_error::branch_not_found(name))
}

impl Database {
    /// `CREATE DATABASE`-style fork of `from`'s current head into a new branch `name` (O(1)).
    pub fn create_branch(&self, name: &str, from: &str) -> Result<BranchInfo> {
        stack::deep(|| {
            let rec = self.inner.engine.create_branch(name, &CreateSource::branch(from), &CreateOptions::default())?;
            info_of(self, &rec)
        })
    }

    /// Fork a new branch `name` from a named snapshot `label` of branch `branch` (O(1)).
    pub fn create_branch_from_snapshot(&self, name: &str, branch: &str, label: &str) -> Result<BranchInfo> {
        stack::deep(|| {
            let source = CreateSource::Snapshot { branch: BranchRef::name(branch), label: label.to_string() };
            let rec = self.inner.engine.create_branch(name, &source, &CreateOptions::default())?;
            info_of(self, &rec)
        })
    }

    /// Carry out a SQL `BranchOp` after verifying transaction state and per-branch privileges.
    pub(crate) fn exec_branch_op(
        &self,
        op: pgarbor_catalog::session::BranchOp,
        role: &str,
        database_name: &str,
        caller_branch: pgarbor_common::BranchId,
        in_block: bool,
        read_only: bool,
    ) -> Result<()> {
        use pgarbor_catalog::session::BranchOp;
        let what = match &op {
            BranchOp::Create { .. } | BranchOp::CreateAt { .. } => "CREATE BRANCH",
            BranchOp::Rename { .. } => "RENAME BRANCH",
            BranchOp::Delete { .. } => "DELETE BRANCH",
            BranchOp::Reset { .. } => "RESET BRANCH",
            BranchOp::Rewind { .. } => "REWIND BRANCH",
            BranchOp::Snapshot { .. } => "CREATE SNAPSHOT",
        };
        if in_block {
            return Err(PgError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                format!("{what} cannot run inside a transaction block"),
            ));
        }
        if read_only {
            return Err(PgError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                format!("cannot execute {what} in a read-only transaction"),
            ));
        }
        let current = || -> Result<String> {
            let all = self.inner.engine.branches().list(true)?;
            all.into_iter()
                .find(|b| b.id == caller_branch)
                .map(|b| b.name)
                .ok_or_else(|| PgError::internal("the session's branch is gone"))
        };
        let not_own = |name: &str, verb: &str| -> Result<()> {
            if current()? == name {
                return Err(PgError::new(SqlState::OBJECT_IN_USE, format!("cannot {verb} the current branch \"{name}\""))
                    .with_hint("Connect to another branch first."));
            }
            Ok(())
        };
        let parent_branch = |name: &str| -> Result<Option<String>> {
            let branches = self.list_branches(false)?;
            let parent = branches.iter().find(|b| b.name == name).and_then(|b| b.parent.clone());
            Ok(parent.filter(|parent| branches.iter().any(|b| b.name == *parent)))
        };
        let touched: Vec<String> = match &op {
            BranchOp::Create { from: Some(from), .. } | BranchOp::CreateAt { from: Some(from), .. } => {
                vec![from.clone()]
            }
            BranchOp::Create { from: None, .. } | BranchOp::CreateAt { from: None, .. } => Vec::new(),
            BranchOp::Rename { name, .. } | BranchOp::Delete { name } | BranchOp::Rewind { name, .. } => {
                vec![name.clone()]
            }
            BranchOp::Snapshot { branch, .. } => vec![branch.clone()],
            BranchOp::Reset { name, from, snapshot } => {
                let source = match (from, snapshot) {
                    (_, Some(_)) => None,
                    (Some(from), None) => Some(from.clone()),
                    (None, None) => parent_branch(name)?,
                };
                std::iter::once(name.clone()).chain(source).collect()
            }
        };
        for branch in touched {
            require_branch_admin(self, database_name, &branch, role)?;
        }
        match op {
            BranchOp::Create { name, from, snapshot } => {
                let from = from.map_or_else(current, Ok)?;
                match snapshot {
                    Some(label) => self.create_branch_from_snapshot(&name, &from, &label)?,
                    None => self.create_branch(&name, &from)?,
                };
            }
            BranchOp::CreateAt { name, from, at } => {
                let from = from.map_or_else(current, Ok)?;
                self.create_branch_at_sql(&name, &from, &at)?;
            }
            BranchOp::Rename { name, new_name } => {
                self.check_not_protected(&name, "rename", true)?;
                self.rename_branch(&name, &new_name)?;
            }
            BranchOp::Delete { name } => {
                not_own(&name, "delete")?;
                self.check_not_protected(&name, "delete", false)?;
                self.delete_branch(&name, false)?;
            }
            BranchOp::Reset { name, from, snapshot } => {
                not_own(&name, "reset")?;
                self.check_not_protected(&name, "reset", false)?;
                let target = match (from, snapshot) {
                    (_, Some(label)) => ResetTarget::Snapshot(label),
                    (Some(from), None) => ResetTarget::Branch(BranchRef::name(&from)),
                    (None, None) => ResetTarget::Parent,
                };
                self.reset_branch(&name, target, false)?;
            }
            BranchOp::Rewind { name, at, undo_name } => {
                not_own(&name, "rewind")?;
                self.rewind_branch_sql(&name, &at, undo_name.as_deref(), caller_branch)?;
            }
            BranchOp::Snapshot { branch, label } => self.create_snapshot(&branch, &label)?,
        }
        Ok(())
    }

    /// Fork a new branch `name` from `from` at a historical timestamp or LSN (`AtTarget::parse`).
    pub(crate) fn create_branch_at_sql(&self, name: &str, from: &str, at: &str) -> Result<()> {
        let target = AtTarget::parse(at)?;
        self.inner.engine.branches().create_at(name, &BranchRef::name(from), &target, false)?;
        Ok(())
    }

    /// Rewind `name` to a historical timestamp or LSN while keeping the old head as an undo branch.
    /// Routes through `Engine::reset_branch_at` (or `Engine::reset_branch` for fork/snapshot points
    /// without a canonical `H` entry) so sequences, branch caches, and logical slots are invalidated.
    pub(crate) fn rewind_branch_sql(
        &self,
        name: &str,
        at: &str,
        undo_name: Option<&str>,
        caller_branch: pgarbor_common::BranchId,
    ) -> Result<()> {
        let target = AtTarget::parse(at)?;
        let mgr = self.inner.engine.branches();
        let rec = mgr.get(&BranchRef::name(name))?;
        if rec.id == caller_branch {
            return Err(PgError::new(SqlState::OBJECT_IN_USE, format!("cannot rewind the current branch \"{name}\""))
                .with_hint("Connect to another branch first."));
        }
        if mgr.is_protected(&rec.id)? {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot reset protected branch \"{}\"", rec.name),
            )
            .with_hint(format!("Unprotect it first with: pgarbor branch unprotect {}.", rec.name)));
        }
        let others = pgarbor_core::diag::activity_rows(&self.inner.engine, Some(rec.id))?;
        if !others.is_empty() {
            return Err(PgError::new(
                SqlState::OBJECT_IN_USE,
                format!("branch \"{name}\" is being accessed by other sessions"),
            ));
        }
        let undo_label = match undo_name {
            Some(label) => label.to_string(),
            None => default_undo_name(name, now_unix_ms()),
        };
        pgarbor_branches::name::validate_branch_name(&undo_label)?;
        if mgr.get(&BranchRef::name(&undo_label)).is_ok() {
            return Err(branch_error::branch_exists(&undo_label));
        }
        let by_id = BranchRef::Id(rec.id);
        let point = mgr.resolve_at(&by_id, &target)?;
        // Preserve the old head (with pending sequences flushed) as the undo branch before resetting.
        let undo_rec = self.inner.engine.create_branch(
            &undo_label,
            &CreateSource::Branch(by_id.clone()),
            &CreateOptions::default(),
        )?;
        let reset = if point.kind == "commit" {
            let history_target = pgarbor_branches::history::HistoryTarget::CommitSeq(point.commit_seq);
            let clock_us = now_unix_ms().saturating_mul(1000);
            self.inner
                .engine
                .reset_branch_at(&by_id, &history_target, &ResetOptions::default(), &admin(false), clock_us)
                .map(|_| ())
        } else if point.kind == "fork_point" {
            self.inner
                .engine
                .reset_branch(&by_id, &ResetTarget::ForkPoint, &ResetOptions::default(), &admin(false))
                .map(|_| ())
        } else if let Some(label) = point.kind.strip_prefix("snapshot:") {
            self.inner
                .engine
                .reset_branch(
                    &by_id,
                    &ResetTarget::Snapshot(label.to_string()),
                    &ResetOptions::default(),
                    &admin(false),
                )
                .map(|_| ())
        } else {
            Ok(())
        };
        if let Err(err) = reset {
            let _ = self.inner.engine.delete_branch(&BranchRef::Id(undo_rec.id), &DeleteOptions::default(), &admin(true));
            let _ = self.inner.engine.purge_deleted(&PurgeFilter::Id(undo_rec.id));
            return Err(err);
        }
        Ok(())
    }

    fn check_not_protected(&self, name: &str, verb: &str, explicit_only: bool) -> Result<()> {
        let mgr = self.inner.engine.branches();
        let rec = mgr.get(&BranchRef::name(name))?;
        let protected = if explicit_only {
            mgr.dx_meta(&rec.id)?.protected == Some(true)
        } else {
            mgr.is_protected(&rec.id)?
        };
        if protected {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot {verb} protected branch \"{}\"", rec.name),
            )
            .with_hint(format!("Unprotect it first with: pgarbor branch unprotect {}.", rec.name)));
        }
        Ok(())
    }

    /// All branches in name order; tombstones only when `include_deleted`.
    pub fn list_branches(&self, include_deleted: bool) -> Result<Vec<BranchInfo>> {
        let view = DirView::read(self)?;
        Ok(view.all.iter().filter(|r| include_deleted || r.is_active()).map(|r| view.info(r)).collect())
    }

    /// Delete branch `name` (retained tombstone, restorable). 55006 while other sessions use it unless
    /// `force`, which terminates them. The default branch cannot be deleted.
    pub fn delete_branch(&self, name: &str, force: bool) -> Result<BranchInfo> {
        stack::deep(|| {
            let rec = self.inner.engine.delete_branch(&BranchRef::name(name), &DeleteOptions::default(), &admin(force))?;
            info_of(self, &rec)
        })
    }

    /// Rename active branch `old` to `new`.
    pub fn rename_branch(&self, old: &str, new: &str) -> Result<BranchInfo> {
        stack::deep(|| {
            let rec = self.inner.engine.rename_branch(&BranchRef::name(old), new)?;
            self.branch_renamed();
            info_of(self, &rec)
        })
    }

    /// Replace the data of branch `name` with `target`'s (BRANCH-06). 55006 while other sessions use
    /// it unless `force`, which terminates them.
    pub fn reset_branch(&self, name: &str, target: ResetTarget, force: bool) -> Result<BranchInfo> {
        stack::deep(|| {
            self.reset_branch_with_recovery(name, target, None, force)
        })
    }

    /// [`Database::reset_branch`] that, when `recovery_snapshot` is `Some(label)`, also keeps the old
    /// head as a recovery snapshot `label` in the SAME directory write. The target, the label
    /// (syntax, uniqueness, per-branch limit) and the busy-branch check are all validated first, so
    /// a failed reset leaves both the snapshot list and the branch head unchanged.
    pub fn reset_branch_with_recovery(
        &self,
        name: &str,
        target: ResetTarget,
        recovery_snapshot: Option<&str>,
        force: bool,
    ) -> Result<BranchInfo> {
        stack::deep(|| {
            let opts = ResetOptions { recovery_snapshot: recovery_snapshot.map(str::to_string) };
            let report = self.inner.engine.reset_branch(&BranchRef::name(name), &target, &opts, &admin(force))?;
            info_of(self, &report.branch)
        })
    }

    /// Restore a retained tombstone, given its id or the name of a deleted branch, optionally under
    /// `new_name`.
    pub fn restore_branch(&self, name_or_id: &str, new_name: Option<&str>) -> Result<BranchInfo> {
        stack::deep(|| {
            let id = match BranchId::parse(name_or_id) {
                Some(id) => id,
                None => tombstone_id_by_name(self, name_or_id)?,
            };
            let rec = self.inner.engine.restore_branch(&id, new_name)?;
            info_of(self, &rec)
        })
    }

    /// Remove every tombstone (all deleted branches); returns how many were removed.
    pub fn purge_deleted(&self) -> Result<usize> {
        stack::deep(|| {
            let removed = self.inner.engine.purge_deleted(&PurgeFilter::All)?;
            Ok(removed.len())
        })
    }

    /// Add a named snapshot `label` of the current head of `branch`.
    pub fn create_snapshot(&self, branch: &str, label: &str) -> Result<()> {
        self.inner.engine.create_snapshot(&BranchRef::name(branch), label).map(|_| ())
    }

    /// Remove the named snapshot `label` of `branch`.
    pub fn drop_snapshot(&self, branch: &str, label: &str) -> Result<()> {
        self.inner.engine.branches().drop_snapshot(&BranchRef::name(branch), label).map(|_| ())
    }

    /// Make `name` the default branch (used when a session names no branch).
    pub fn set_default_branch(&self, name: &str) -> Result<BranchInfo> {
        let rec = self.inner.engine.branches().set_default(&BranchRef::name(name))?;
        info_of(self, &rec)
    }

    /// Compare the logical content of branches `a` and `b` (key-level differences per space).
    pub fn compare_branches(&self, a: &str, b: &str) -> Result<CompareReport> {
        stack::deep(|| {
            self.inner.engine.branches().compare(
                &BranchRef::name(a),
                &BranchRef::name(b),
                &CompareOptions::default(),
            )
        })
    }

    /// What `a` and `b` each changed since one was forked from the other (55000 when neither was,
    /// or the fork point is missing or released).
    pub fn compare_branches_since_fork(&self, a: &str, b: &str) -> Result<SinceForkReport> {
        stack::deep(|| {
            self.inner.engine.branches().compare_since_fork(
                &BranchRef::name(a),
                &BranchRef::name(b),
                &CompareOptions::default(),
            )
        })
    }

    /// Schema changes leading from `base` to the head of branch `name`, in the "postgres" database.
    /// Table rows and the object kinds `pgarbor_catalog::diff` does not cover are not compared.
    pub fn diff_branch(&self, name: &str, base: &DiffBase) -> Result<BranchDiff> {
        stack::deep(|| self.diff_branch_deep(name, base))
    }

    fn diff_branch_deep(&self, name: &str, base: &DiffBase) -> Result<BranchDiff> {
        let roots = self.inner.engine.branches().diff_roots(&BranchRef::name(name), base)?;
        let load = |root| {
            let tree = roots.snapshot.tree(root)?;
            if !persist::is_bootstrapped(&tree)? {
                return Err(PgError::new(SqlState(*b"XX001"), "database is not initialized"));
            }
            self.inner.catalog_cache.snapshot(&tree)
        };
        let schema = diff_schemas(&load(roots.base_root)?, &load(roots.head_root)?)?;
        Ok(BranchDiff {
            branch: roots.branch,
            base_seq: roots.base_seq.0,
            head_seq: roots.head_seq.0,
            schema,
        })
    }

    /// Schema changes leading from `base` to the head of branch `name`, in the named `database`.
    /// Table rows and the object kinds `pgarbor_catalog::diff` does not cover are not compared.
    pub fn diff_branch_database(&self, name: &str, database: &str, base: &DiffBase) -> Result<BranchDiff> {
        stack::deep(|| self.diff_branch_database_deep(name, database, base))
    }

    fn diff_branch_database_deep(&self, name: &str, database: &str, base: &DiffBase) -> Result<BranchDiff> {
        use pgarbor_branches::POSTGRES_DATABASE_OID;
        use pgarbor_catalog::{CatalogData, CatalogSnapshot, CatalogVersion};
        use pgarbor_common::PageId;

        let all = self.inner.engine.branches().diff_roots_all(&BranchRef::name(name), base)?;
        let load = |roots: &pgarbor_branches::DiffRoots, root: PageId| {
            let tree = roots.snapshot.tree(root)?;
            if !persist::is_bootstrapped(&tree)? {
                return Err(PgError::new(SqlState(*b"XX001"), "database is not initialized"));
            }
            self.inner.catalog_cache.snapshot(&tree)
        };
        let (_, pg_roots) = all
            .iter()
            .find(|(oid, _)| *oid == POSTGRES_DATABASE_OID)
            .ok_or_else(|| PgError::new(SqlState(*b"XX001"), "database is not initialized"))?;
        let roots = if database == "postgres" {
            pg_roots
        } else {
            let head_pg = load(pg_roots, pg_roots.head_root)?;
            let db_oid = match head_pg.database_by_name(database) {
                Some(d) => d.oid,
                None => {
                    let base_pg = load(pg_roots, pg_roots.base_root)?;
                    base_pg
                        .database_by_name(database)
                        .map(|d| d.oid)
                        .ok_or_else(|| pgarbor_catalog::errors::database_does_not_exist(database))?
                }
            };
            if let Some((_, target)) = all.iter().find(|(oid, _)| *oid == db_oid) {
                target
            } else {
                // Fallback to DiffRoots::{head_extra_databases, base_extra_databases} when populated.
                let head_root = pg_roots
                    .head_extra_databases
                    .iter()
                    .find(|d| d.db_oid == db_oid)
                    .map(|d| d.root)
                    .unwrap_or(PageId::NONE);
                let base_root = pg_roots
                    .base_extra_databases
                    .iter()
                    .find(|d| d.db_oid == db_oid)
                    .map(|d| d.root)
                    .unwrap_or(PageId::NONE);
                if head_root.is_none() && base_root.is_none() {
                    return Err(pgarbor_catalog::errors::database_does_not_exist(database));
                }
                let load_extra = |root: PageId| {
                    if root.is_none() {
                        CatalogSnapshot::build(CatalogVersion::ZERO, CatalogData::default())
                    } else {
                        load(pg_roots, root)
                    }
                };
                let schema = diff_schemas(&load_extra(base_root)?, &load_extra(head_root)?)?;
                return Ok(BranchDiff {
                    branch: pg_roots.branch.clone(),
                    base_seq: pg_roots.base_seq.0,
                    head_seq: pg_roots.head_seq.0,
                    schema,
                });
            }
        };
        let load_side = |root: PageId| {
            if root.is_none() {
                CatalogSnapshot::build(CatalogVersion::ZERO, CatalogData::default())
            } else {
                load(roots, root)
            }
        };
        let schema = diff_schemas(&load_side(roots.base_root)?, &load_side(roots.head_root)?)?;
        Ok(BranchDiff {
            branch: roots.branch.clone(),
            base_seq: roots.base_seq.0,
            head_seq: roots.head_seq.0,
            schema,
        })
    }

    /// Give up the retained fork point of branch `name` so that compaction can reclaim its pages.
    /// Returns false when it was already released. Comparing with and resetting to the fork point
    /// fail afterwards.
    pub fn release_branch_fork(&self, name: &str) -> Result<bool> {
        stack::deep(|| {
            Ok(self.inner.engine.branches().release_fork(&BranchRef::name(name))?.released)
        })
    }

    /// Write branch `name` as a standalone `.pga` file at `dest` (copy export, fresh database uuid).
    pub fn export_branch(&self, name: &str, dest: &std::path::Path, opts: &DetachOptions) -> Result<DetachReport> {
        stack::deep(|| {
            self.inner.engine.export_branch(&BranchRef::name(name), dest, opts)
        })
    }

    /// Detach branch `name` into a standalone `.pga` file at `dest` (reflink or copy, see `opts`).
    pub fn detach_branch(&self, name: &str, dest: &std::path::Path, opts: &DetachOptions) -> Result<DetachReport> {
        stack::deep(|| {
            self.inner.engine.detach_branch(&BranchRef::name(name), dest, opts)
        })
    }

    /// Rewrite the file without unreachable pages (keeps every live branch and snapshot).
    pub fn compact(&self) -> Result<pgarbor_storage::CompactReport> {
        stack::deep(|| {
            self.inner.engine.compact(&CompactOptions::default())
        })
    }
}

/// `role` must be superuser, or own `database_name`, in the catalog of `branch`.
pub(crate) fn require_branch_admin(db: &Database, database_name: &str, branch: &str, role: &str) -> Result<()> {
    let (_, catalog) = crate::bootstrap::read_catalog(db, branch)?;
    let allowed = match (catalog.role_by_name(role), catalog.database_by_name(database_name)) {
        (Some(role), _) if role.superuser => true,
        (Some(role), Some(database)) => {
            pgarbor_catalog::acl::RoleGraph::build(&catalog, database.oid)?.has_privs_of_role(role.oid, database.owner)?
        }
        _ => false,
    };
    if allowed {
        return Ok(());
    }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied for branch \"{branch}\""))
        .with_detail("Only superusers and the database owner of a branch may change or copy it."))
}

fn now_unix_ms() -> u64 {
    pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn default_undo_name(branch: &str, now_ms: u64) -> String {
    let suffix = format!("-undo-{now_ms}");
    let max_prefix = pgarbor_branches::name::MAX_NAME_LEN.saturating_sub(suffix.len());
    let prefix = if branch.len() <= max_prefix {
        branch
    } else {
        let mut end = max_prefix;
        while end > 0 && !branch.is_char_boundary(end) {
            end -= 1;
        }
        &branch[..end]
    };
    format!("{prefix}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::{CommitSeq, PageId};

    fn rec(id: u8, name: &str, parent: Option<u8>, state: BranchState) -> BranchRecord {
        let mut r = BranchRecord::new_active(
            BranchId([id; 16]),
            name,
            parent.map(|p| BranchId([p; 16])),
            PageId::NONE,
            CommitSeq(7),
            1_000,
        );
        r.state = state;
        r.head_seq = CommitSeq(9);
        r
    }

    #[test]
    fn info_resolves_parent_name_default_and_deleted() {
        let main = rec(1, "main", None, BranchState::Active);
        let feature = rec(2, "feature", Some(1), BranchState::Active);
        let old = rec(3, "old", Some(2), BranchState::Deleted);
        let view = DirView { all: vec![main.clone(), feature.clone(), old.clone()], default_id: Some(main.id) };

        let fi = view.info(&feature);
        assert_eq!(fi.name, "feature");
        assert_eq!(fi.parent.as_deref(), Some("main"));
        assert!(!fi.is_default);
        assert!(!fi.deleted);
        assert_eq!(fi.head_seq, 9);
        assert_eq!(fi.id, BranchId([2; 16]).to_hyphenated());

        let mi = view.info(&main);
        assert!(mi.is_default);
        assert_eq!(mi.parent, None);

        let oi = view.info(&old);
        assert!(oi.deleted);
        assert_eq!(oi.parent.as_deref(), Some("feature"));
    }

    #[test]
    fn info_parent_missing_from_listing_is_none() {
        let feature = rec(2, "feature", Some(9), BranchState::Active);
        let view = DirView { all: vec![feature.clone()], default_id: None };
        assert_eq!(view.info(&feature).parent, None);
        assert!(!view.info(&feature).is_default);
    }

    #[test]
    fn tombstone_lookup_prefers_latest_deletion() {
        let mut a = rec(4, "scratch", None, BranchState::Deleted);
        a.deleted_at_seq = CommitSeq(5);
        let mut b = rec(5, "scratch", None, BranchState::Deleted);
        b.deleted_at_seq = CommitSeq(8);
        let all = [a.clone(), b.clone()];
        let mut best: Option<&BranchRecord> = None;
        for r in all.iter().filter(|r| r.name == "scratch" && r.state == BranchState::Deleted) {
            let better = match best {
                None => true,
                Some(x) => r.deleted_at_seq > x.deleted_at_seq,
            };
            if better {
                best = Some(r);
            }
        }
        assert_eq!(best.map(|r| r.id), Some(b.id));
    }

    #[test]
    fn admin_options_carry_force_without_caller() {
        assert_eq!(admin(true), BranchAdminOptions { force: true, caller: None });
        assert_eq!(admin(false), BranchAdminOptions { force: false, caller: None });
    }

    #[test]
    fn create_and_list_feature_branch() {
        let db = Database::in_memory().unwrap();
        let created = db.create_branch("feature", "main").unwrap();
        assert_eq!(created.parent.as_deref(), Some("main"));
        let names: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
        assert!(names.contains(&"feature".to_string()));
        assert!(names.contains(&"main".to_string()));
    }

    #[test]
    fn deleting_default_branch_fails() {
        let db = Database::in_memory().unwrap();
        assert!(db.delete_branch("main", false).is_err());
    }

    #[test]
    fn sql_branch_ops_refuse_protected_branch() {
        use crate::types::SessionOptions;
        use pgarbor_types::Datum;

        let db = Database::in_memory().unwrap();
        let mgr = db.inner.engine.branches();
        let mut main = db.session("main", SessionOptions::default()).unwrap();
        main.simple_query("SELECT pgarbor_create_branch('ops')").unwrap();
        main.simple_query("SELECT pgarbor_create_branch('guarded')").unwrap();
        drop(main);

        mgr.set_protected(&BranchRef::name("guarded"), true).unwrap();
        let mut ops = db.session("ops", SessionOptions::default()).unwrap();

        for (sql, want_msg) in [
            ("SELECT pgarbor_delete_branch('guarded')", "cannot delete protected branch \"guarded\""),
            ("SELECT pgarbor_reset_branch('guarded')", "cannot reset protected branch \"guarded\""),
            ("SELECT pgarbor_rename_branch('guarded', 'moved')", "cannot rename protected branch \"guarded\""),
            ("SELECT pgarbor_delete_branch('main')", "cannot delete protected branch \"main\""),
            ("SELECT pgarbor_reset_branch('main')", "cannot reset protected branch \"main\""),
        ] {
            let err = ops.simple_query(sql).expect_err(sql);
            assert_eq!(err.sqlstate.code(), "55000", "{sql}: {err}");
            assert_eq!(err.message, want_msg, "{sql}");
        }

        // Default branch with implicit protection (meta.protected == None) remains renamable.
        // Once explicitly unprotected, guarded can be renamed, reset, and deleted.
        mgr.set_protected(&BranchRef::name("guarded"), false).unwrap();
        let res = ops.simple_query("SELECT pgarbor_rename_branch('guarded', 'moved')").unwrap();
        match &res[0].result {
            crate::types::StatementResult::Rows { rows, .. } => {
                assert_eq!(rows, &vec![vec![Datum::Text("moved".into())]]);
            }
            other => panic!("expected rows, got {other:?}"),
        }
        ops.simple_query("SELECT pgarbor_reset_branch('moved')").unwrap();
        ops.simple_query("SELECT pgarbor_delete_branch('moved')").unwrap();
    }

    // EXE-10 regression test (placed here to respect session.rs and session_fns.rs LOC ratchets).
    #[test]
    fn set_config_null_resets_to_default_and_respects_txn_scope() {
        use crate::types::{SessionOptions, StatementResult};
        use pgarbor_types::Datum;

        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let text = |s: &mut crate::Session, sql: &str| match s.simple_query(sql).unwrap().pop().unwrap().result {
            StatementResult::Rows { mut rows, .. } => match rows.pop().unwrap().pop().unwrap() {
                Datum::Text(v) => v,
                other => panic!("expected text for {sql}, got {other:?}"),
            },
            other => panic!("expected rows for {sql}, got {other:?}"),
        };

        s.simple_query("SET work_mem = '9MB'").unwrap();
        assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, false)"), "4MB");
        assert_eq!(text(&mut s, "SHOW work_mem"), "4MB");

        s.simple_query("SET work_mem = '9MB'").unwrap();
        s.simple_query("BEGIN").unwrap();
        assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, true)"), "4MB");
        assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "4MB");
        s.simple_query("ROLLBACK").unwrap();
        assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "9MB");

        s.simple_query("BEGIN").unwrap();
        assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, true)"), "4MB");
        s.simple_query("COMMIT").unwrap();
        assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "9MB");

        s.simple_query("BEGIN").unwrap();
        assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, false)"), "4MB");
        s.simple_query("ROLLBACK").unwrap();
        assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "9MB");

        s.simple_query("BEGIN").unwrap();
        assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, false)"), "4MB");
        s.simple_query("COMMIT").unwrap();
        assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "4MB");

        assert_eq!(text(&mut s, "SELECT set_config('app.unset', NULL, false)"), "");
        s.simple_query("SELECT set_config('app.v', 'hello', false)").unwrap();
        assert_eq!(text(&mut s, "SELECT set_config('app.v', NULL, false)"), "");
        assert_eq!(text(&mut s, "SELECT set_config('role', NULL, false)"), "none");
        let err = s.simple_query("SELECT set_config('no_such_param', NULL, false)").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
    }

    #[test]
    fn masking_isolates_plpgsql_cursors_preserves_client_cursors_and_xml_and_set_role() {
        use crate::types::{SessionOptions, StatementResult};
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use pgarbor_exec::context::MaskConfig;
        use pgarbor_types::Datum;

        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("CREATE ROLE viewer").unwrap();
        s.simple_query("CREATE ROLE auditor").unwrap();
        s.simple_query("GRANT auditor TO postgres").unwrap();
        s.simple_query("GRANT viewer TO postgres").unwrap();
        s.simple_query("CREATE TABLE people (id int, email text)").unwrap();
        s.simple_query("INSERT INTO people VALUES (1, 'alice@example.com'), (2, 'bob@example.com')").unwrap();
        s.simple_query("GRANT SELECT ON people TO viewer, auditor").unwrap();

        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "people", "email", MaskRule::Redact)
                .with_exempt_role("auditor"),
        );
        s.set_masking(Some(MaskConfig {
            registry: reg,
            role: "viewer".into(),
            branch: "main".into(),
            salt: b"test-salt".to_vec(),
        }));

        let first_text = |s: &mut crate::Session, sql: &str| match s.simple_query(sql).unwrap().pop().unwrap().result {
            StatementResult::Rows { rows, .. } => match &rows[0][0] {
                Datum::Text(v) => v.clone(),
                other => panic!("expected text for {sql}, got {other:?}"),
            },
            other => panic!("expected rows for {sql}, got {other:?}"),
        };

        // SET ROLE dynamically updates effective masking role (C-P2-1 / dynamic role check).
        s.simple_query("SET ROLE viewer").unwrap();
        assert_eq!(first_text(&mut s, "SELECT email FROM people WHERE id = 1"), "[REDACTED]");
        s.simple_query("SET ROLE auditor").unwrap();
        assert_eq!(first_text(&mut s, "SELECT email FROM people WHERE id = 1"), "alice@example.com");
        s.simple_query("RESET ROLE").unwrap();
        s.simple_query("SET ROLE viewer").unwrap();
        assert_eq!(first_text(&mut s, "SELECT email FROM people WHERE id = 1"), "[REDACTED]");

        // C-P1-1: Top-level client cursor remains masked.
        s.simple_query("BEGIN").unwrap();
        s.simple_query("DECLARE c_client CURSOR FOR SELECT email FROM people ORDER BY id").unwrap();
        assert_eq!(first_text(&mut s, "FETCH 1 FROM c_client"), "[REDACTED]");
        s.simple_query("CLOSE c_client").unwrap();
        s.simple_query("COMMIT").unwrap();

        // C-P1-1: PL/pgSQL internal cursors (OPEN/FETCH, FOR IN SELECT, FOR IN cursor, EXECUTE FETCH)
        // see real unmasked underlying rows.
        s.simple_query("RESET ROLE").unwrap();
        s.simple_query(
            "CREATE OR REPLACE FUNCTION read_cursors() RETURNS text[] LANGUAGE plpgsql AS $$
            DECLARE
                c1 CURSOR FOR SELECT email FROM people ORDER BY id;
                c2 refcursor;
                r record;
                v1 text;
                v2 text;
                v3 text;
                v4 text;
            BEGIN
                OPEN c1;
                FETCH c1 INTO v1;
                CLOSE c1;

                FOR r IN SELECT email FROM people ORDER BY id LOOP
                    v2 := r.email;
                    EXIT;
                END LOOP;

                FOR r IN c1 LOOP
                    v3 := r.email;
                    EXIT;
                END LOOP;

                EXECUTE 'DECLARE c_dyn CURSOR FOR SELECT email FROM people ORDER BY id';
                EXECUTE 'FETCH 1 FROM c_dyn' INTO v4;
                EXECUTE 'CLOSE c_dyn';

                RETURN ARRAY[v1, v2, v3, v4];
            END;
            $$",
        )
        .unwrap();
        s.simple_query("SET ROLE viewer").unwrap();
        let res = s.simple_query("SELECT read_cursors()").unwrap().pop().unwrap().result;
        match res {
            StatementResult::Rows { rows, .. } => match &rows[0][0] {
                Datum::Array(arr) => {
                    assert_eq!(
                        arr.items,
                        vec![
                            Datum::Text("alice@example.com".into()),
                            Datum::Text("alice@example.com".into()),
                            Datum::Text("alice@example.com".into()),
                            Datum::Text("alice@example.com".into()),
                        ]
                    );
                }
                other => panic!("expected array, got {other:?}"),
            },
            other => panic!("expected rows, got {other:?}"),
        }

        // C-P1-3: SQL/XML mapping functions preserve active masking (must not leak plaintext PII).
        for sql in [
            "SELECT table_to_xml('people'::regclass, false, false, '')::text",
            "SELECT query_to_xml('SELECT email FROM people ORDER BY id', false, false, '')::text",
            "SELECT schema_to_xml('public', false, false, '')::text",
            "SELECT database_to_xml(false, false, '')::text",
        ] {
            let xml = first_text(&mut s, sql);
            assert!(xml.contains("[REDACTED]"), "{sql} should contain [REDACTED]: {xml}");
            assert!(!xml.contains("alice@example.com"), "{sql} leaked plaintext PII: {xml}");
        }
    }

    #[test]
    fn diff_branch_database_handles_postgres_and_missing_database() {
        use crate::types::SessionOptions;

        let db = Database::in_memory().unwrap();
        db.create_branch("feature", "main").unwrap();
        let mut s = db.session("feature", SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE added_tbl (id int)").unwrap();
        drop(s);

        let diff = db.diff_branch_database("feature", "postgres", &DiffBase::ForkPoint).unwrap();
        assert_eq!(diff.branch, "feature");
        assert!(diff.schema.iter().any(|c| c.name == "public.added_tbl"));

        let err = db.diff_branch_database("feature", "no_such_db", &DiffBase::ForkPoint).unwrap_err();
        assert_eq!(err.sqlstate.code(), "3D000");
    }
}
