//! `BranchManager`: one storage commit per branch operation. CONTRACT. Fully implemented glue
//! (no lease): every method delegates to `directory`/`ops`/`history`/`compare`/`space`/`handle`/
//! `export`/`detach`, whose bodies are leased.
//!
//! Concurrency: each mutating method holds the container's single writer (`begin_write`) for the
//! duration of one small directory update, so branch operations serialize with pgarbor-core's
//! data commits. Readers never block. pgarbor-core wraps the destructive operations (delete,
//! reset, purge) with active-session checks; calling them directly bypasses those checks (CLI
//! offline mode owns the file exclusively, so there are no sessions).
use crate::compare::{self, CompareReport, SinceForkReport};
use crate::detach::{self, DetachReport};
use crate::directory::{self, DirectoryStatus};
use crate::error;
use crate::export;
use crate::handle::{self, HandleFile};
use crate::history::{self, DiffBase, DiffRoots, ResetReport};
use crate::keys;
use crate::name;
use crate::ops::{self, ForkRelease, OpCtx};
use crate::options::*;
use crate::record::{
    BranchRecord, DatabaseRoot, ForkBase, ForkPoint, NamedSnapshot, POSTGRES_DATABASE_OID,
};
use crate::resolver::BranchRootResolver;
use crate::space::{self, BranchSpace};
use pgarbor_common::{BranchId, CommitSeq, KvRead, KvWrite, Oid, PageId, PgError, Result, SqlState};
use pgarbor_storage::format::superblock::now_unix_ms;
use pgarbor_storage::{CompactOptions, CompactReport, Container, DoctorReport, Snapshot, SpaceReport, VerifyLevel};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Name of the first branch of a new database.
pub const DEFAULT_BRANCH_NAME: &str = "main";

const META_DX_PREFIX: &str = "dx:";
const META_BRANCH_PORTS: &str = "branch_ports";

/// One recorded point in a branch's history (`pgarbor history <branch>` and `--at`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPoint {
    pub commit_seq: CommitSeq,
    /// `commit_seq * 4096` until the redo log replaces commit-based LSNs.
    pub lsn: u64,
    /// UTC Unix timestamp in microseconds.
    pub time_unix_us: i64,
    pub data_root: PageId,
    /// Extra logical database roots as `(db_oid, root)`.
    #[serde(default)]
    pub extra_databases: Vec<(Oid, PageId)>,
    /// `"commit"`, `"head"`, `"fork_point"`, or `"snapshot:<label>"`.
    pub kind: String,
}

/// Summary of an expiry sweep (`BranchManager::sweep_expired`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepReport {
    /// Active branches soft-deleted during this sweep.
    pub deleted: Vec<String>,
    /// Expired deleted tombstones purged during this sweep.
    pub purged: Vec<String>,
    /// Expired branches skipped with reason (default, protected, active sessions, or children).
    pub skipped: Vec<(String, String)>,
}

// CONTRACT
#[derive(Clone, Debug)]
pub struct BranchManager {
    container: Container,
}

impl BranchManager {
    /// Wrap a container without checking the directory (tests, tools).
    pub fn new(container: Container) -> BranchManager {
        BranchManager { container }
    }

    /// Wrap and validate: `check_format` → `Ready` is fine; `Empty` on a writable container is
    /// initialized with branch "main" (this also repairs a create that crashed before its first
    /// directory commit); `Empty` on a read-only container → `error::directory_missing`.
    pub fn open(container: Container) -> Result<BranchManager> {
        let m = BranchManager::new(container);
        let snap = m.container.snapshot();
        match directory::check_format(&snap.directory())? {
            DirectoryStatus::Ready => {}
            DirectoryStatus::Empty => {
                if m.container.is_read_only() {
                    return Err(crate::error::directory_missing(m.container.path()));
                }
                m.initialize(DEFAULT_BRANCH_NAME)?;
            }
        }
        Ok(m)
    }

    pub fn container(&self) -> &Container {
        &self.container
    }

    pub fn snapshot(&self) -> Snapshot {
        self.container.snapshot()
    }

    /// Run `f` against the directory inside one storage write transaction and commit it.
    /// `f` gets the directory as `KvWrite` and the commit context. Errors from `f` abort (nothing
    /// becomes durable). Returns `f`'s value and the durable commit sequence.
    pub fn write<T>(&self, f: impl FnOnce(&mut dyn KvWrite, &OpCtx) -> Result<T>) -> Result<(T, CommitSeq)> {
        let mut w = self.container.begin_write()?;
        let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: now_unix_ms() };
        let dir = w.directory_root();
        let (value, new_dir) = {
            let mut t = w.tree(dir);
            let value = f(&mut t, &ctx)?;
            (value, t.root())
        };
        w.set_directory_root(new_dir);
        let seq = w.commit()?;
        Ok((value, seq))
    }

    /// Initialize an empty directory with its first branch (empty data tree).
    pub fn initialize(&self, name: &str) -> Result<BranchRecord> {
        self.write(|dir, ctx| ops::initialize(dir, ctx, name, PageId::NONE, None)).map(|(r, _)| r)
    }

    pub fn list(&self, include_deleted: bool) -> Result<Vec<BranchRecord>> {
        directory::list(&self.snapshot().directory(), include_deleted)
    }

    /// Active branch by name or id.
    pub fn get(&self, branch: &BranchRef) -> Result<BranchRecord> {
        directory::resolve(&self.snapshot().directory(), branch)
    }

    /// The default branch (`Mdefault_branch`), if set and active.
    pub fn default_branch(&self) -> Result<Option<BranchRecord>> {
        let snap = self.snapshot();
        let dir = snap.directory();
        match directory::default_branch(&dir)? {
            Some(id) => directory::resolve(&dir, &BranchRef::Id(id)).map(Some),
            None => Ok(None),
        }
    }

    /// The `ALTER SYSTEM` settings of the file.
    pub fn auto_conf(&self) -> Result<Vec<(String, String)>> {
        let snap = self.snapshot();
        directory::auto_conf(&snap.directory())
    }

    /// Change the `ALTER SYSTEM` settings in one commit.
    pub fn alter_auto_conf(&self, change: impl FnOnce(&mut Vec<(String, String)>)) -> Result<()> {
        self.write(|dir, _| {
            let mut settings = directory::auto_conf(dir)?;
            change(&mut settings);
            directory::store_auto_conf(dir, &settings)
        })
        .map(|_| ())
    }

    /// How far the replication origins have come.
    pub fn replication_progress(&self) -> Result<Vec<(u32, u64, u64)>> {
        let snap = self.snapshot();
        directory::replication_progress(&snap.directory())
    }

    /// Set or forget the progress of one origin, in one commit.
    pub fn set_replication_progress(&self, origin: u32, progress: Option<(u64, u64)>) -> Result<()> {
        self.write(|dir, _| {
            let mut all = directory::replication_progress(dir)?;
            all.retain(|p| p.0 != origin);
            all.extend(progress.map(|(remote, local)| (origin, remote, local)));
            all.sort_unstable();
            directory::store_replication_progress(dir, &all)
        })
        .map(|_| ())
    }

    pub fn create(&self, name: &str, source: &CreateSource, opts: &CreateOptions) -> Result<BranchRecord> {
        self.write(|dir, ctx| ops::create(dir, ctx, name, source, opts)).map(|(r, _)| r)
    }

    pub fn rename(&self, branch: &BranchRef, new_name: &str) -> Result<BranchRecord> {
        self.write(|dir, ctx| ops::rename(dir, ctx, branch, new_name)).map(|(r, _)| r)
    }

    pub fn delete(&self, branch: &BranchRef, opts: &DeleteOptions) -> Result<BranchRecord> {
        self.write(|dir, ctx| ops::delete(dir, ctx, branch, opts)).map(|(r, _)| r)
    }

    pub fn restore(&self, id: &BranchId, new_name: Option<&str>) -> Result<BranchRecord> {
        self.write(|dir, ctx| ops::restore(dir, ctx, id, new_name)).map(|(r, _)| r)
    }

    pub fn purge_deleted(&self, filter: &PurgeFilter) -> Result<Vec<BranchId>> {
        self.write(|dir, ctx| ops::purge_deleted(dir, ctx, filter)).map(|(r, _)| r)
    }

    pub fn set_default(&self, branch: &BranchRef) -> Result<BranchRecord> {
        self.write(|dir, ctx| ops::set_default(dir, ctx, branch)).map(|(r, _)| r)
    }

    pub fn create_snapshot(&self, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
        self.write(|dir, ctx| history::create_snapshot(dir, ctx, branch, label)).map(|(r, _)| r)
    }

    pub fn drop_snapshot(&self, branch: &BranchRef, label: &str) -> Result<NamedSnapshot> {
        self.write(|dir, ctx| history::drop_snapshot(dir, ctx, branch, label)).map(|(r, _)| r)
    }

    pub fn reset(&self, branch: &BranchRef, target: &ResetTarget, opts: &ResetOptions) -> Result<ResetReport> {
        self.write(|dir, ctx| history::reset(dir, ctx, branch, target, opts)).map(|(r, _)| r)
    }

    /// Give up the retained fork point of a branch (`ops::release_fork`).
    pub fn release_fork(&self, branch: &BranchRef) -> Result<ForkRelease> {
        self.write(|dir, ctx| ops::release_fork(dir, ctx, branch)).map(|(r, _)| r)
    }

    pub fn compare(&self, a: &BranchRef, b: &BranchRef, opts: &CompareOptions) -> Result<CompareReport> {
        compare::compare(&self.snapshot(), a, b, opts)
    }

    /// What `a` and `b` each changed since one was forked from the other.
    pub fn compare_since_fork(&self, a: &BranchRef, b: &BranchRef, opts: &CompareOptions) -> Result<SinceForkReport> {
        compare::compare_since_fork(&self.snapshot(), a, b, opts)
    }

    /// The trees to compare to see what `branch` changed relative to `base`.
    pub fn diff_roots(&self, branch: &BranchRef, base: &DiffBase) -> Result<DiffRoots> {
        history::diff_roots(self.snapshot(), branch, base)
    }

    /// Multi-database version of [`Self::diff_roots`]: returns `(db_oid, DiffRoots)` for
    /// `postgres` (oid 5) and every extra logical database present on either side, resolved from
    /// one consistent snapshot.
    pub fn diff_roots_all(&self, branch: &BranchRef, base: &DiffBase) -> Result<Vec<(Oid, DiffRoots)>> {
        let snapshot = self.snapshot();
        let dir = snapshot.directory();
        let rec = directory::resolve(&dir, branch)?;
        let mut db_oids = BTreeSet::new();
        db_oids.insert(POSTGRES_DATABASE_OID);
        for d in &rec.extra_databases {
            db_oids.insert(d.db_oid);
        }
        let (base_seq, base_main_root, base_extras) = match base {
            DiffBase::ForkPoint => {
                let (fork, root, databases) = history::retained_fork(&rec)?;
                (fork.seq, root, databases)
            }
            DiffBase::Branch(other) => {
                let other_rec = directory::resolve(&dir, other)?;
                (other_rec.head_seq, other_rec.data_root, other_rec.extra_databases)
            }
            DiffBase::Snapshot(label) => {
                let snap = rec.snapshot(label).ok_or_else(|| error::snapshot_not_found(&rec.name, label))?;
                if rec.extra_databases.iter().any(|d| !d.root.is_none()) {
                    return Err(PgError::unimplemented(
                        "BR-06",
                        "comparing branches with several databases against a snapshot",
                    ));
                }
                (snap.created_seq, snap.root, Vec::new())
            }
        };
        for d in &base_extras {
            db_oids.insert(d.db_oid);
        }
        drop(dir);
        let mut out = Vec::with_capacity(db_oids.len());
        for db_oid in db_oids {
            let head_root = rec.database_root(db_oid).unwrap_or(PageId::NONE);
            let base_root = if db_oid == POSTGRES_DATABASE_OID {
                base_main_root
            } else {
                base_extras
                    .iter()
                    .find(|d| d.db_oid == db_oid)
                    .map(|d| d.root)
                    .unwrap_or(PageId::NONE)
            };
            out.push((
                db_oid,
                DiffRoots {
                    snapshot: snapshot.clone(),
                    branch: rec.name.clone(),
                    head_root,
                    head_seq: rec.head_seq,
                    base_root,
                    base_seq,
                    head_extra_databases: rec.extra_databases.clone(),
                    base_extra_databases: base_extras.clone(),
                },
            ));
        }
        Ok(out)
    }

    // ---- B1-B5 DX metadata, protection, ports, auth, history, undo reset, expiry sweep ----

    fn load_dx_meta_kv(dir: &dyn KvRead, id: &BranchId) -> Result<BranchDxMeta> {
        let key = keys::meta_key(&format!("{META_DX_PREFIX}{}", id.to_hyphenated()));
        match dir.get(&key)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| error::directory_corrupt(format!("bad branch DX metadata: {e}"))),
            None => Ok(BranchDxMeta::default()),
        }
    }

    fn store_dx_meta_kv(dir: &mut dyn KvWrite, id: &BranchId, meta: &BranchDxMeta) -> Result<()> {
        let key = keys::meta_key(&format!("{META_DX_PREFIX}{}", id.to_hyphenated()));
        let bytes = serde_json::to_vec(meta)
            .map_err(|e| PgError::internal(format!("cannot encode branch DX metadata: {e}")))?;
        dir.put(&key, &bytes)
    }

    fn load_ports_kv(dir: &dyn KvRead) -> Result<BTreeMap<String, u16>> {
        match dir.get(&keys::meta_key(META_BRANCH_PORTS))? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| error::directory_corrupt(format!("bad branch port map: {e}"))),
            None => Ok(BTreeMap::new()),
        }
    }

    fn store_ports_kv(dir: &mut dyn KvWrite, ports: &BTreeMap<String, u16>) -> Result<()> {
        let bytes = serde_json::to_vec(ports)
            .map_err(|e| PgError::internal(format!("cannot encode branch port map: {e}")))?;
        dir.put(&keys::meta_key(META_BRANCH_PORTS), &bytes)
    }

    fn history_points_kv(dir: &dyn KvRead, rec: &BranchRecord) -> Result<Vec<HistoryPoint>> {
        let entries = directory::list_history(dir, &rec.id)?;
        let mut points: Vec<HistoryPoint> = entries
            .into_iter()
            .map(|e| HistoryPoint {
                commit_seq: e.commit_seq,
                lsn: history::commit_seq_to_lsn(e.commit_seq),
                time_unix_us: i64::try_from(e.time_us).unwrap_or(i64::MAX),
                data_root: e.data_root,
                extra_databases: e.extra_databases.into_iter().map(|d| (d.db_oid, d.root)).collect(),
                kind: "commit".to_string(),
            })
            .collect();
        let mut seen: BTreeSet<u64> = points.iter().map(|p| p.commit_seq.0).collect();

        if let Some(fork) = rec.known_fork()
            && let ForkBase::Retained { root, databases } = fork.base
            && seen.insert(fork.seq.0)
        {
            points.push(HistoryPoint {
                commit_seq: fork.seq,
                lsn: history::commit_seq_to_lsn(fork.seq),
                time_unix_us: i64::try_from(fork.unix_ms).unwrap_or(i64::MAX).saturating_mul(1000),
                data_root: root,
                extra_databases: databases.into_iter().map(|d| (d.db_oid, d.root)).collect(),
                kind: "fork_point".to_string(),
            });
        }
        for s in &rec.snapshots {
            if seen.insert(s.created_seq.0) {
                points.push(HistoryPoint {
                    commit_seq: s.created_seq,
                    lsn: history::commit_seq_to_lsn(s.created_seq),
                    time_unix_us: i64::try_from(s.created_unix_ms).unwrap_or(i64::MAX).saturating_mul(1000),
                    data_root: s.root,
                    extra_databases: Vec::new(),
                    kind: format!("snapshot:{}", s.label),
                });
            }
        }
        if seen.insert(rec.head_seq.0) {
            points.push(HistoryPoint {
                commit_seq: rec.head_seq,
                lsn: history::commit_seq_to_lsn(rec.head_seq),
                time_unix_us: i64::try_from(rec.updated_unix_ms).unwrap_or(i64::MAX).saturating_mul(1000),
                data_root: rec.data_root,
                extra_databases: rec.extra_databases.iter().map(|d| (d.db_oid, d.root)).collect(),
                kind: "head".to_string(),
            });
        }
        points.sort_by_key(|p| (p.commit_seq.0, p.time_unix_us));
        Ok(points)
    }

    fn resolve_at_kv(dir: &dyn KvRead, branch: &BranchRef, target: &AtTarget) -> Result<HistoryPoint> {
        let rec = directory::resolve(dir, branch)?;
        let points = Self::history_points_kv(dir, &rec)?;
        let Some(oldest) = points.first() else {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("branch \"{branch}\" has no recorded history"),
            ));
        };
        let chosen = match *target {
            AtTarget::Lsn(lsn) => points.iter().rfind(|p| p.lsn <= lsn),
            AtTarget::TimestampUnixMicros(us) => points.iter().rfind(|p| p.time_unix_us <= us),
        };
        match chosen {
            Some(p) => Ok(p.clone()),
            None => Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "requested point is outside the history window of branch \"{branch}\"; oldest recorded time is {} (LSN {})",
                    AtTarget::format_timestamp_utc(oldest.time_unix_us),
                    AtTarget::format_lsn(oldest.lsn)
                ),
            )),
        }
    }

    fn is_protected_kv(dir: &dyn KvRead, id: &BranchId) -> Result<bool> {
        let meta = Self::load_dx_meta_kv(dir, id)?;
        match meta.protected {
            Some(flag) => Ok(flag),
            None => Ok(directory::default_branch(dir)? == Some(*id)),
        }
    }

    pub fn dx_meta(&self, id: &BranchId) -> Result<BranchDxMeta> {
        Self::load_dx_meta_kv(&self.snapshot().directory(), id)
    }

    pub fn update_dx_meta(
        &self,
        id: &BranchId,
        f: impl FnOnce(&mut BranchDxMeta),
    ) -> Result<BranchDxMeta> {
        self.write(|dir, _| {
            let _ = directory::load_record(&*dir, id)?.ok_or_else(|| error::branch_id_not_found(id))?;
            let mut meta = Self::load_dx_meta_kv(&*dir, id)?;
            f(&mut meta);
            Self::store_dx_meta_kv(dir, id, &meta)?;
            Ok(meta)
        })
        .map(|(m, _)| m)
    }

    /// Record the timestamp of a connection on `id`.
    pub fn record_connection(&self, id: &BranchId, connected_unix_ms: u64) -> Result<()> {
        self.update_dx_meta(id, |m| m.last_connected_unix_ms = Some(connected_unix_ms)).map(|_| ())
    }

    /// True if `id` is protected (defaults to `true` for the default branch, `false` otherwise).
    pub fn is_protected(&self, id: &BranchId) -> Result<bool> {
        Self::is_protected_kv(&self.snapshot().directory(), id)
    }

    /// Explicitly protect or unprotect a branch (including the default branch).
    pub fn set_protected(&self, branch: &BranchRef, protected: bool) -> Result<BranchDxMeta> {
        self.write(|dir, _| {
            let rec = directory::resolve(&*dir, branch)?;
            let mut meta = Self::load_dx_meta_kv(&*dir, &rec.id)?;
            meta.protected = Some(protected);
            Self::store_dx_meta_kv(dir, &rec.id, &meta)?;
            Ok(meta)
        })
        .map(|(m, _)| m)
    }

    /// Delete a branch while enforcing branch protection (default branch is protected until
    /// explicitly unprotected or `opts.allow_default` is set).
    pub fn delete_checked(&self, branch: &BranchRef, opts: &DeleteOptions) -> Result<BranchRecord> {
        self.write(|dir, ctx| {
            let rec = directory::resolve(&*dir, branch)?;
            if !opts.allow_default && Self::is_protected_kv(&*dir, &rec.id)? {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("cannot delete protected branch \"{}\"", rec.name),
                )
                .with_hint(format!(
                    "Unprotect it first with: pgarbor branch unprotect {}.",
                    rec.name
                )));
            }
            ops::delete(dir, ctx, branch, opts)
        })
        .map(|(r, _)| r)
    }

    /// Reset `branch` to `target` in one atomic commit while keeping the old head as a named
    /// active undo branch (`undo_branch_name`). Refuses protected branches unless `allow_protected`.
    pub fn reset_with_undo(
        &self,
        branch: &BranchRef,
        target: &ResetTarget,
        undo_branch_name: &str,
        allow_protected: bool,
    ) -> Result<(ResetReport, BranchRecord)> {
        self.write(|dir, ctx| {
            let rec = directory::resolve(&*dir, branch)?;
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
            name::validate_branch_name(undo_branch_name)?;
            if directory::lookup_name(&*dir, undo_branch_name)?.is_some() {
                return Err(error::branch_exists(undo_branch_name));
            }
            let undo_id = ops::new_branch_id();
            let mut undo_rec = BranchRecord::new_active(
                undo_id,
                undo_branch_name,
                Some(rec.id),
                rec.data_root,
                ctx.commit_seq,
                ctx.now_unix_ms,
            );
            undo_rec.extra_databases = rec.extra_databases.clone();
            undo_rec.fork = Some(ForkPoint {
                source: rec.id,
                seq: ctx.commit_seq,
                unix_ms: ctx.now_unix_ms,
                base: ForkBase::Retained {
                    root: rec.data_root,
                    databases: rec.extra_databases.clone(),
                },
            });
            let report = history::reset(dir, ctx, branch, target, &ResetOptions::default())?;
            directory::store_record(dir, &undo_rec)?;
            directory::store_name(dir, undo_branch_name, &undo_id)?;
            Ok((report, undo_rec))
        })
        .map(|(v, _)| v)
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_storage::{MemVfs, Vfs};
    use std::sync::Arc;

    #[test]
    fn canonical_history_survives_compact_and_cleans_on_delete_and_purge() {
        let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
        let c = Container::create_with(vfs, Path::new("/hist.pga"), &pgarbor_storage::CreateOptions::default()).unwrap();
        let mgr = BranchManager::open(c).unwrap();
        let main_ref = BranchRef::name("main");

        // Commit tree root `r1` ("v1"), then commit a new head `r2` ("v2") in a separate WriteTxn
        // so copy-on-write preserves `r1` intact.
        let mut w1 = mgr.container().begin_write().unwrap();
        let r1 = w1.put(PageId::NONE, b"k", b"v1").unwrap().root;
        let dir1 = w1.directory_root();
        let ctx1 = OpCtx { commit_seq: w1.commit_seq(), now_unix_ms: 1000 };
        let (main_id, new_dir1) = {
            let mut t = w1.tree(dir1);
            let rec = directory::resolve(&t, &main_ref).unwrap();
            ops::advance_head(&mut t, &ctx1, &rec.id, rec.generation, POSTGRES_DATABASE_OID, r1).unwrap();
            (rec.id, t.root())
        };
        w1.set_directory_root(new_dir1);
        let seq1 = w1.commit().unwrap();

        let mut w2 = mgr.container().begin_write().unwrap();
        let r2 = w2.put(r1, b"k", b"v2").unwrap().root;
        let dir2 = w2.directory_root();
        let ctx2 = OpCtx { commit_seq: w2.commit_seq(), now_unix_ms: 2000 };
        let new_dir2 = {
            let mut t = w2.tree(dir2);
            let rec = directory::resolve(&t, &main_ref).unwrap();
            ops::advance_head(&mut t, &ctx2, &rec.id, rec.generation, POSTGRES_DATABASE_OID, r2).unwrap();
            t.root()
        };
        w2.set_directory_root(new_dir2);
        w2.commit().unwrap();

        // Record the older tree root via `record_history_point` — must use canonical `H` key.
        mgr.record_history_point(
            &main_ref,
            HistoryPoint {
                commit_seq: seq1,
                lsn: history::commit_seq_to_lsn(seq1),
                time_unix_us: 1_000_000,
                data_root: r1,
                extra_databases: Vec::new(),
                kind: "commit".to_string(),
            },
        )
        .unwrap();

        // Confirm no legacy Mhist: key exists and canonical H key does.
        let snap = mgr.snapshot();
        let dir_snap = snap.directory();
        assert!(dir_snap.get(&keys::meta_key(&format!("hist:{}", main_id.to_hyphenated()))).unwrap().is_none());
        assert!(directory::load_history_entry(&dir_snap, &main_id, seq1).unwrap().is_some());
        drop(dir_snap);
        drop(snap);

        // Compact must trace and remap the H entry's root so `create_at` reads "v1".
        mgr.compact(&CompactOptions::default()).unwrap();
        let past = mgr
            .create_at("past", &main_ref, &AtTarget::TimestampUnixMicros(1_000_000), false)
            .unwrap();
        let snap = mgr.snapshot();
        assert_eq!(snap.tree(past.data_root).unwrap().get(b"k").unwrap(), Some(b"v1".to_vec()));
        drop(snap);

        // Delete with !retain removes H entries for the branch.
        let feat = mgr.create("feat", &CreateSource::Branch(main_ref.clone()), &CreateOptions::default()).unwrap();
        mgr.record_history_point(
            &BranchRef::Id(feat.id),
            HistoryPoint {
                commit_seq: CommitSeq(50),
                lsn: history::commit_seq_to_lsn(CommitSeq(50)),
                time_unix_us: 2_000_000,
                data_root: PageId::NONE,
                extra_databases: Vec::new(),
                kind: "commit".to_string(),
            },
        )
        .unwrap();
        mgr.delete(&BranchRef::Id(feat.id), &DeleteOptions { retain: false, allow_default: false }).unwrap();
        assert!(directory::list_history(&mgr.snapshot().directory(), &feat.id).unwrap().is_empty());

        // Delete with retain keeps H entries, then purge_deleted removes them.
        let feat2 = mgr.create("feat2", &CreateSource::Branch(main_ref), &CreateOptions::default()).unwrap();
        mgr.record_history_point(
            &BranchRef::Id(feat2.id),
            HistoryPoint {
                commit_seq: CommitSeq(60),
                lsn: history::commit_seq_to_lsn(CommitSeq(60)),
                time_unix_us: 3_000_000,
                data_root: PageId::NONE,
                extra_databases: Vec::new(),
                kind: "commit".to_string(),
            },
        )
        .unwrap();
        mgr.delete(&BranchRef::Id(feat2.id), &DeleteOptions { retain: true, allow_default: false }).unwrap();
        assert_eq!(directory::list_history(&mgr.snapshot().directory(), &feat2.id).unwrap().len(), 1);
        mgr.purge_deleted(&PurgeFilter::Id(feat2.id)).unwrap();
        assert!(directory::list_history(&mgr.snapshot().directory(), &feat2.id).unwrap().is_empty());
    }

    #[test]
    fn diff_roots_all_rejects_snapshot_with_extra_databases() {
        use crate::record::DatabaseRoot;
        let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
        let c = Container::create_with(vfs, Path::new("/diff_all.pga"), &pgarbor_storage::CreateOptions::default()).unwrap();
        let mgr = BranchManager::open(c).unwrap();
        let mut main = mgr.get(&BranchRef::name("main")).unwrap();
        main.extra_databases.push(DatabaseRoot { db_oid: 16400, root: PageId(101) });
        let mut txn = mgr.container().begin_write().unwrap();
        let mut bkey = vec![b'B'];
        bkey.extend_from_slice(main.id.as_bytes());
        let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &main.encode().unwrap()).unwrap().root;
        txn.set_directory_root(dir_root);
        txn.commit().unwrap();

        mgr.create_snapshot(&BranchRef::name("main"), "s1").unwrap();
        let err = match mgr
            .diff_roots_all(&BranchRef::name("main"), &DiffBase::Snapshot("s1".into()))
        {
            Ok(_) => panic!("expected BR-06 for multi-db snapshot diff_roots_all"),
            Err(e) => e,
        };
        assert_eq!(err.sqlstate.code(), "0A000");
        assert!(err.detail.as_deref().unwrap_or("").contains("BR-06"));
    }

    #[test]
    fn diff_roots_all_allows_snapshot_with_dropped_extra_database() {
        use crate::record::DatabaseRoot;
        let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
        let c = Container::create_with(vfs, Path::new("/diff_all_dropped.pga"), &pgarbor_storage::CreateOptions::default()).unwrap();
        let mgr = BranchManager::open(c).unwrap();
        let mut main = mgr.get(&BranchRef::name("main")).unwrap();
        main.extra_databases.push(DatabaseRoot { db_oid: 16400, root: PageId::NONE });
        let mut txn = mgr.container().begin_write().unwrap();
        let mut bkey = vec![b'B'];
        bkey.extend_from_slice(main.id.as_bytes());
        let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &main.encode().unwrap()).unwrap().root;
        txn.set_directory_root(dir_root);
        txn.commit().unwrap();

        mgr.create_snapshot(&BranchRef::name("main"), "s1").unwrap();
        let roots = mgr
            .diff_roots_all(&BranchRef::name("main"), &DiffBase::Snapshot("s1".into()))
            .expect("dropped extra database should not trigger BR-06");
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].0, POSTGRES_DATABASE_OID);
        assert_eq!(roots[1].0, 16400);
        assert!(roots[1].1.head_root.is_none());
        assert!(roots[1].1.base_root.is_none());
    }
}
