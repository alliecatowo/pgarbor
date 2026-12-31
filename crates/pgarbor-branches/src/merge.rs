//! Three-way merge-base discovery and key-level conflict analysis for two branches.
//!
//! Uses retained [`ForkPoint`] records in the branch directory to find the common ancestor of
//! two diverged branches (direct fork, reverse fork, sibling branches, or multi-hop lineage),
//! then compares both branches against that base with [`compare::changed_keys`] so the cost
//! scales with divergence rather than database size.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use pgarbor_common::{BranchId, CommitSeq, KvRead, Oid, PageId, PgError, Result, RowHeader, SqlState};
use pgarbor_storage::Snapshot;

use crate::compare::{changed_keys, SpaceKind};
use crate::directory;
use crate::options::BranchRef;
use crate::record::{BranchRecord, DatabaseRoot, ForkBase, ForkStatus, POSTGRES_DATABASE_OID};

/// Conflict resolution strategy for a three-way merge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeResolution {
    /// Refuse to mutate the target branch when any true 3-way conflict exists.
    #[default]
    Fail,
    /// Keep the target (`--into`) branch's value on conflicts.
    Ours,
    /// Take the source branch's value on conflicts.
    Theirs,
}

impl MergeResolution {
    pub fn as_str(self) -> &'static str {
        match self {
            MergeResolution::Fail => "fail",
            MergeResolution::Ours => "ours",
            MergeResolution::Theirs => "theirs",
        }
    }
}

/// How the merge-base root can be materialized via [`crate::CreateSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "source", content = "branch_id")]
pub enum MergeBaseSource {
    /// The retained fork point of the named branch ID.
    ForkPointOf(BranchId),
    /// The current head of the named branch ID (only when one branch directly contains the other).
    BranchHead(BranchId),
}

/// Relationship between source, target, and their merge-base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeBaseKind {
    /// `src` was forked from `dst` (directly or through ancestors).
    SrcForkedFromDst,
    /// `dst` was forked from `src` (directly or through ancestors).
    DstForkedFromSrc,
    /// Both `src` and `dst` descend from a common ancestor branch.
    CommonAncestor,
}

/// Common ancestor state of two branches, resolved from retained fork points.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct MergeBase {
    pub ancestor_branch_id: BranchId,
    pub ancestor_branch_name: Option<String>,
    pub seq: CommitSeq,
    pub root: PageId,
    pub extra_databases: Vec<DatabaseRoot>,
    pub source: MergeBaseSource,
    pub kind: MergeBaseKind,
    /// True when `dst` has not changed since the merge-base (`src` is strictly ahead or equal).
    pub fast_forward: bool,
    /// True when `src` has not changed since the merge-base (nothing to merge).
    pub already_up_to_date: bool,
}

impl MergeBase {
    /// Root page of logical database `db_oid` at the merge-base.
    pub fn database_root(&self, db_oid: Oid) -> PageId {
        if db_oid == POSTGRES_DATABASE_OID {
            self.root
        } else {
            self.extra_databases
                .iter()
                .find(|d| d.db_oid == db_oid)
                .map_or(PageId::NONE, |d| d.root)
        }
    }
}

/// Kind of key-level three-way conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// Both branches inserted the same key with different values.
    InsertInsert,
    /// Both branches updated the same key to different values.
    ModifyModify,
    /// Target (`ours`) deleted the key while source (`theirs`) modified it.
    DeleteModify,
    /// Target (`ours`) modified the key while source (`theirs`) deleted it.
    ModifyDelete,
}

/// One conflicting key reported by [`three_way_diff`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ThreeWayConflict {
    pub space: SpaceKind,
    pub kind: ConflictKind,
    pub key_hex: String,
}

/// Per-keyspace summary of a three-way comparison.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SpaceThreeWay {
    pub space: SpaceKind,
    /// Keys changed only on `src` (`theirs`) since the merge-base.
    pub theirs_only: u64,
    /// Keys changed only on `dst` (`ours`) since the merge-base.
    pub ours_only: u64,
    /// Keys changed identically on both sides (convergent, not a conflict).
    pub convergent: u64,
    /// Keys changed incompatibly on both sides (true 3-way conflict).
    pub conflicts: u64,
}

/// Storage-level three-way diff between `src` (`theirs`) and `dst` (`ours`) from their merge-base.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ThreeWayReport {
    pub src: String,
    pub dst: String,
    pub base: MergeBase,
    pub spaces: Vec<SpaceThreeWay>,
    pub conflicts: Vec<ThreeWayConflict>,
    pub conflict_count: u64,
    pub truncated: bool,
}

/// One retained fork point encountered while walking a branch's ancestry.
#[derive(Clone, Debug)]
struct ForkStep {
    /// Branch ID where this step sits (the ancestor branch).
    ancestor_id: BranchId,
    /// Branch ID whose retained fork point holds this snapshot.
    holder_id: BranchId,
    seq: CommitSeq,
    root: PageId,
    databases: Vec<DatabaseRoot>,
}

/// Walk the retained fork ancestry of `start`, returning a map from ancestor `BranchId` to the
/// earliest fork point at which `start`'s lineage branched off that ancestor.
fn ancestor_forks(dir: &dyn KvRead, start: &BranchRecord) -> Result<Vec<ForkStep>> {
    let mut steps = Vec::new();
    let mut visited = BTreeSet::new();
    let mut current = start.clone();
    loop {
        if !visited.insert(current.id) {
            break;
        }
        let next_id = match current.fork_status() {
            ForkStatus::Recorded(fork) => {
                if let ForkBase::Retained { root, databases } = fork.base {
                    steps.push(ForkStep {
                        ancestor_id: fork.source,
                        holder_id: current.id,
                        seq: fork.seq,
                        root,
                        databases,
                    });
                }
                if fork.source != current.id {
                    Some(fork.source)
                } else {
                    None
                }
            }
            ForkStatus::NotRecorded => current.parent.filter(|pid| *pid != current.id),
            ForkStatus::NoParent => None,
        };
        let Some(pid) = next_id else { break };
        match directory::load_record(dir, &pid)? {
            Some(rec) => current = rec,
            None => break,
        }
    }
    Ok(steps)
}

fn same_extra_roots(a: &[DatabaseRoot], b: &[DatabaseRoot]) -> bool {
    let mut na: Vec<DatabaseRoot> = a.iter().copied().filter(|d| !d.root.is_none()).collect();
    let mut nb: Vec<DatabaseRoot> = b.iter().copied().filter(|d| !d.root.is_none()).collect();
    na.sort_by_key(|d| (d.db_oid, d.root.0));
    nb.sort_by_key(|d| (d.db_oid, d.root.0));
    na == nb
}

fn same_roots(
    rec: &BranchRecord,
    root: PageId,
    extra: &[DatabaseRoot],
) -> bool {
    rec.data_root == root && same_extra_roots(&rec.extra_databases, extra)
}

/// Locate the common ancestor (merge-base) of two active branches `src` and `dst`.
///
/// Errors:
/// - `22023` (`INVALID_PARAMETER_VALUE`) when `src` and `dst` name the same branch.
/// - `55000` (`OBJECT_NOT_IN_PREREQUISITE_STATE`) when no retained common fork point connects them.
pub fn find_merge_base(
    dir: &dyn KvRead,
    src: &BranchRecord,
    dst: &BranchRecord,
) -> Result<MergeBase> {
    if src.id == dst.id {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("cannot merge branch \"{}\" into itself", src.name),
        ));
    }

    let src_steps = ancestor_forks(dir, src)?;
    let dst_steps = ancestor_forks(dir, dst)?;

    // Direct or transitive ancestry: `dst` appears as an ancestor of `src`.
    let src_to_dst = src_steps.iter().find(|s| s.ancestor_id == dst.id);
    // Direct or transitive ancestry: `src` appears as an ancestor of `dst`.
    let dst_to_src = dst_steps.iter().find(|s| s.ancestor_id == src.id);

    let chosen = match (src_to_dst, dst_to_src) {
        (Some(a), Some(b)) => {
            // Mutual reset history: the later fork point is the closer common state.
            if a.seq >= b.seq {
                (a, MergeBaseKind::SrcForkedFromDst)
            } else {
                (b, MergeBaseKind::DstForkedFromSrc)
            }
        }
        (Some(a), None) => (a, MergeBaseKind::SrcForkedFromDst),
        (None, Some(b)) => (b, MergeBaseKind::DstForkedFromSrc),
        (None, None) => {
            // Look for a shared ancestor branch reached via retained fork points on both sides.
            // Map ancestor_id -> ForkStep for `dst`.
            let dst_map: BTreeMap<BranchId, &ForkStep> =
                dst_steps.iter().map(|s| (s.ancestor_id, s)).collect();
            let mut best: Option<&ForkStep> = None;
            for s_step in &src_steps {
                if let Some(d_step) = dst_map.get(&s_step.ancestor_id) {
                    // The earlier fork point on the shared ancestor is guaranteed to be an
                    // ancestor of both branches (the later branch inherited everything up to it).
                    let candidate = if s_step.seq <= d_step.seq { s_step } else { *d_step };
                    if best.is_none_or(|b| candidate.seq > b.seq) {
                        best = Some(candidate);
                    }
                }
            }
            let Some(step) = best else {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!(
                        "branches \"{}\" and \"{}\" have no retained common ancestor",
                        src.name, dst.name
                    ),
                )
                .with_hint("ensure neither branch's fork point was released"));
            };
            (step, MergeBaseKind::CommonAncestor)
        }
    };

    let (step, kind) = chosen;
    let ancestor_branch_name = directory::load_record(dir, &step.ancestor_id)?.map(|r| r.name);
    let already_up_to_date = same_roots(src, step.root, &step.databases);
    let fast_forward = same_roots(dst, step.root, &step.databases);

    Ok(MergeBase {
        ancestor_branch_id: step.ancestor_id,
        ancestor_branch_name,
        seq: step.seq,
        root: step.root,
        extra_databases: step.databases.clone(),
        source: MergeBaseSource::ForkPointOf(step.holder_id),
        kind,
        fast_forward,
        already_up_to_date,
    })
}

/// Strip the version header from relation row values before equality comparison, matching
/// [`crate::compare::diff_trees`].
fn normalized_content<'a>(key: &[u8], val: &'a [u8]) -> Result<&'a [u8]> {
    if matches!(SpaceKind::of_key(key), SpaceKind::Relation(_)) {
        RowHeader::content(val)
    } else {
        Ok(val)
    }
}

fn opt_content_eq(key: &[u8], a: Option<&[u8]>, b: Option<&[u8]>) -> Result<bool> {
    match (a, b) {
        (None, None) => Ok(true),
        (Some(x), Some(y)) => Ok(normalized_content(key, x)? == normalized_content(key, y)?),
        _ => Ok(false),
    }
}

fn hex_key(key: &[u8]) -> String {
    let mut s = String::with_capacity(key.len() * 2);
    for b in key {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Fail closed with `BR-MERGE` (`0A000`) when any branch record carries additional logical databases.
///
/// Retained for callers that have not yet wired multi-database execution (for example CLI merge
/// apply). Storage-level [`three_way_diff`] supports additional databases natively.
pub fn reject_extra_databases(
    r_src: &crate::BranchRecord,
    r_dst: &crate::BranchRecord,
    base: &MergeBase,
) -> Result<()> {
    if !r_src.extra_databases.is_empty() || !r_dst.extra_databases.is_empty() || !base.extra_databases.is_empty() {
        return Err(PgError::unimplemented(
            "BR-MERGE",
            "three-way merge diff does not yet support branches with additional databases",
        ));
    }
    Ok(())
}

/// Compute a storage-level three-way diff between `src` (`theirs`) and `dst` (`ours`) across
/// `postgres` (OID 5) and all additional logical databases present on `base`, `src`, or `dst`.
///
/// Absent database roots on any side are treated as empty trees (`PageId::NONE`). Conflicts in
/// non-`postgres` databases prefix `key_hex` with `db:<oid>:` so identical keys in distinct
/// databases cannot collide, and `spaces` tracks entries per `(db_oid, SpaceKind)`.
pub fn three_way_diff(
    snap: &Snapshot,
    src: &BranchRef,
    dst: &BranchRef,
    max_conflicts: usize,
) -> Result<ThreeWayReport> {
    let dir = snap.directory();
    let r_src = directory::resolve(&dir, src)?;
    let r_dst = directory::resolve(&dir, dst)?;
    let base = find_merge_base(&dir, &r_src, &r_dst)?;

    let mut report = ThreeWayReport {
        src: r_src.name.clone(),
        dst: r_dst.name.clone(),
        base: base.clone(),
        spaces: Vec::new(),
        conflicts: Vec::new(),
        conflict_count: 0,
        truncated: false,
    };

    if (r_src.data_root == r_dst.data_root
        && same_extra_roots(&r_src.extra_databases, &r_dst.extra_databases))
        || base.already_up_to_date
    {
        return Ok(report);
    }

    let mut db_oids = BTreeSet::new();
    db_oids.insert(POSTGRES_DATABASE_OID);
    for d in &base.extra_databases {
        db_oids.insert(d.db_oid);
    }
    for d in &r_src.extra_databases {
        db_oids.insert(d.db_oid);
    }
    for d in &r_dst.extra_databases {
        db_oids.insert(d.db_oid);
    }

    let keep_key = |k: &[u8]| {
        !pgarbor_common::rowver::is_version_key(k) && !pgarbor_common::stats_keys::is_stats_key(k)
    };

    let mut per_space: BTreeMap<(Oid, SpaceKind), SpaceThreeWay> = BTreeMap::new();
    fn entry_for(
        map: &mut BTreeMap<(Oid, SpaceKind), SpaceThreeWay>,
        db_oid: Oid,
        space: SpaceKind,
    ) -> &mut SpaceThreeWay {
        map.entry((db_oid, space)).or_insert(SpaceThreeWay {
            space,
            theirs_only: 0,
            ours_only: 0,
            convergent: 0,
            conflicts: 0,
        })
    }

    for db_oid in db_oids {
        let base_root = base.database_root(db_oid);
        let src_root = r_src.database_root(db_oid).unwrap_or(PageId::NONE);
        let dst_root = r_dst.database_root(db_oid).unwrap_or(PageId::NONE);

        if src_root == dst_root {
            continue;
        }

        let base_tree = snap.tree(base_root)?;
        let src_tree = snap.tree(src_root)?;
        let dst_tree = snap.tree(dst_root)?;

        let src_keys: BTreeSet<Vec<u8>> = changed_keys(&base_tree, &src_tree, &[], None)?
            .into_iter()
            .filter(|k| keep_key(k))
            .collect();
        if base.fast_forward {
            for key in &src_keys {
                let space = SpaceKind::of_key(key);
                entry_for(&mut per_space, db_oid, space).theirs_only += 1;
            }
            continue;
        }

        let dst_keys: BTreeSet<Vec<u8>> = changed_keys(&base_tree, &dst_tree, &[], None)?
            .into_iter()
            .filter(|k| keep_key(k))
            .collect();

        for key in src_keys.union(&dst_keys) {
            let in_src = src_keys.contains(key);
            let in_dst = dst_keys.contains(key);
            let space = SpaceKind::of_key(key);

            if in_src && !in_dst {
                // Confirm it truly differs from base after stripping RowHeader.
                let vb = base_tree.get(key)?;
                let vs = src_tree.get(key)?;
                if !opt_content_eq(key, vb.as_deref(), vs.as_deref())? {
                    entry_for(&mut per_space, db_oid, space).theirs_only += 1;
                }
                continue;
            }
            if !in_src && in_dst {
                let vb = base_tree.get(key)?;
                let vd = dst_tree.get(key)?;
                if !opt_content_eq(key, vb.as_deref(), vd.as_deref())? {
                    entry_for(&mut per_space, db_oid, space).ours_only += 1;
                }
                continue;
            }

            // Touched on both sides: inspect normalized content against base and each other.
            let vb = base_tree.get(key)?;
            let vs = src_tree.get(key)?;
            let vd = dst_tree.get(key)?;
            let src_changed = !opt_content_eq(key, vb.as_deref(), vs.as_deref())?;
            let dst_changed = !opt_content_eq(key, vb.as_deref(), vd.as_deref())?;

            match (src_changed, dst_changed) {
                (false, false) => {}
                (true, false) => entry_for(&mut per_space, db_oid, space).theirs_only += 1,
                (false, true) => entry_for(&mut per_space, db_oid, space).ours_only += 1,
                (true, true) => {
                    if opt_content_eq(key, vs.as_deref(), vd.as_deref())? {
                        entry_for(&mut per_space, db_oid, space).convergent += 1;
                    } else {
                        let kind = match (vb.is_some(), vd.is_some(), vs.is_some()) {
                            (false, true, true) => ConflictKind::InsertInsert,
                            (true, true, true) => ConflictKind::ModifyModify,
                            (true, false, true) => ConflictKind::DeleteModify,
                            (true, true, false) => ConflictKind::ModifyDelete,
                            // (false, false, _) / (false, _, false) / (true, false, false) are impossible here
                            _ => ConflictKind::ModifyModify,
                        };
                        entry_for(&mut per_space, db_oid, space).conflicts += 1;
                        report.conflict_count += 1;
                        if report.conflicts.len() < max_conflicts {
                            let key_hex = if db_oid == POSTGRES_DATABASE_OID {
                                hex_key(key)
                            } else {
                                format!("db:{db_oid}:{}", hex_key(key))
                            };
                            report.conflicts.push(ThreeWayConflict { space, kind, key_hex });
                        } else {
                            report.truncated = true;
                        }
                    }
                }
            }
        }
    }

    report.spaces = per_space.into_values().collect();
    Ok(report)
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;
