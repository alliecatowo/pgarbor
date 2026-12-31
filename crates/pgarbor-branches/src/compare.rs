//! Branch compare / divergence report (BRANCH-08). Lease BR-06 (sonnet).
//!
//! Reports HOW two branches differ without claiming any merge semantics (RFC 001 §4.4: "Do not
//! claim SQL row-level merge"). Differences are grouped by the 4-byte keyspace prefix of
//! ARCHITECTURE §4 (catalog = schema divergence, sequences, branch-local metadata, one entry per
//! relation OID = row/index divergence). This crate cannot name relations (no catalog
//! dependency); pgarbor/CLI map `SpaceKind::Relation(oid)` to names with the catalog.
//!
//! # Algorithm (cost proportional to the DIVERGENCE, not to the database)
//!
//! Both trees are copy-on-write descendants of common history, so unchanged subtrees are the very
//! same `PageId`s. `diff_trees` walks both trees in key order with two cursors, each a stack of
//! decoded nodes (`pgarbor_storage::btree::node::decode_node(&src.read_page(id)?)`):
//! 1. If both roots are equal → no differences (O(1); this is the common "fresh branch" case).
//! 2. At any point where both cursors are positioned at the START of a subtree with the same
//!    PageId (same child pointer next to be descended, at the same level), skip that subtree in
//!    both cursors without reading it. Subtree identity implies identical key range and content.
//! 3. Otherwise descend the cursor whose next pending subtree has the smaller lower bound (or
//!    both when equal), down to leaves, and merge leaf entries by key: key only in A →
//!    `only_in_a`, only in B → `only_in_b`, in both with different values → `changed`. Values
//!    are compared without materializing overflow chains when both are `LeafValue::Overflow` with
//!    the same first PageId (equal) — otherwise materialize with `btree::read::materialize` and
//!    compare bytes.
//! 4. Stop counting after `opts.max_differences` differences (set `truncated = true`).
//!
//! A correct simpler fallback the implementer must keep as a test oracle: merge two full
//! `RangeIter` scans. Unit tests must check `diff_trees` == fallback on randomized trees built with
//! a `WriteTxn` (insert/delete random keys on a forked root, then compare).
use crate::record::{BranchRecord, ForkStatus, POSTGRES_DATABASE_OID};
use crate::{directory, history};
use crate::options::{BranchRef, CompareOptions};
use pgarbor_common::{BranchId, CommitSeq, Oid, PageId, PgError, Result, SqlState};
use pgarbor_storage::gc::trace::trace;
use pgarbor_storage::{NamedRoot, Snapshot};
use std::collections::{BTreeMap, BTreeSet};

#[path = "compare_walk.rs"]
mod compare_walk;
pub use compare_walk::{changed_keys, diff_trees};
use compare_walk::walk_diff;

// CONTRACT
/// Keyspace classification of the 4-byte big-endian prefix (ARCHITECTURE §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "oid")]
pub enum SpaceKind {
    /// Prefix 1: catalog rows (schema divergence).
    Catalog,
    /// Prefix 2: sequence state.
    Sequences,
    /// Prefix 3: branch-local metadata.
    BranchMeta,
    /// Prefix >= 16384: data of relation `oid` (table rows or index entries).
    Relation(u32),
    /// Any other prefix, or a key shorter than 4 bytes (reported, never an error).
    Other(u32),
}

impl SpaceKind {
    /// Classify a key by its first 4 bytes (big-endian). Keys shorter than 4 bytes → `Other(0)`.
    pub fn of_key(key: &[u8]) -> SpaceKind {
        let Some(p) = key.get(0..4) else { return SpaceKind::Other(0) };
        let id = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
        match id {
            1 => SpaceKind::Catalog,
            2 => SpaceKind::Sequences,
            3 => SpaceKind::BranchMeta,
            n if n >= pgarbor_common::FIRST_NORMAL_OID => SpaceKind::Relation(n),
            n => SpaceKind::Other(n),
        }
    }
}

// CONTRACT
/// One differing key, for human-readable samples (`key_hex` = lowercase hex of the full key).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct KeyDiffSample {
    pub key_hex: String,
    /// "only_in_a" | "only_in_b" | "changed".
    pub change: String,
}

// CONTRACT
/// Differences within one keyspace.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SpaceDiff {
    pub space: SpaceKind,
    pub only_in_a: u64,
    pub only_in_b: u64,
    pub changed: u64,
    pub samples: Vec<KeyDiffSample>,
}

// CONTRACT
/// Identity of one compared side.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CompareSide {
    pub id: BranchId,
    pub name: String,
    pub root: PageId,
    pub head_seq: CommitSeq,
}

/// Per-database diff entry for extra logical databases (`db_oid != POSTGRES_DATABASE_OID`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DatabaseCompareDiff {
    pub db_oid: Oid,
    pub root_a: PageId,
    pub root_b: PageId,
    pub same_root: bool,
    pub identical: bool,
    pub spaces: Vec<SpaceDiff>,
    pub truncated: bool,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CompareReport {
    pub a: CompareSide,
    pub b: CompareSide,
    /// Same root page (or both empty): definitely identical, nothing was read.
    pub same_root: bool,
    /// No key differences found (implies identical logical content).
    pub identical: bool,
    /// Sorted by `space` ascending; spaces without differences are omitted.
    pub spaces: Vec<SpaceDiff>,
    pub truncated: bool,
    /// Whether one branch's `parent` is the other (direct lineage), for display.
    pub a_is_parent_of_b: bool,
    pub b_is_parent_of_a: bool,
    /// Page accounting (only when `opts.include_pages`): pages reachable from both, only A, only B.
    pub shared_pages: Option<u64>,
    pub exclusive_pages_a: Option<u64>,
    pub exclusive_pages_b: Option<u64>,
    /// Diffs for extra logical databases (`db_oid != 5`), sorted by OID.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_databases: Vec<DatabaseCompareDiff>,
}

fn counted_diffs(spaces: &[SpaceDiff]) -> u64 {
    spaces.iter().map(|s| s.only_in_a + s.only_in_b + s.changed).sum()
}

/// Compare two ACTIVE branches as of `snap` across every logical database (`data_root` plus
/// `extra_databases`).
/// Page accounting traces all database roots of each branch when `opts.include_pages` is set.
pub fn compare(snap: &Snapshot, a: &BranchRef, b: &BranchRef, opts: &CompareOptions) -> Result<CompareReport> {
    let dir = snap.directory();
    let ra = directory::resolve(&dir, a)?;
    let rb = directory::resolve(&dir, b)?;

    let mut db_oids = BTreeSet::new();
    db_oids.insert(POSTGRES_DATABASE_OID);
    for d in &ra.extra_databases {
        db_oids.insert(d.db_oid);
    }
    for d in &rb.extra_databases {
        db_oids.insert(d.db_oid);
    }

    let mut remaining = opts.max_differences;
    let mut same_root = true;
    let mut any_truncated = false;
    let mut main_spaces = Vec::new();
    let mut main_identical = true;
    let mut extra_databases = Vec::new();

    for db_oid in db_oids {
        let root_a = ra.database_root(db_oid).unwrap_or(PageId::NONE);
        let root_b = rb.database_root(db_oid).unwrap_or(PageId::NONE);
        let db_same_root = root_a == root_b;
        same_root &= db_same_root;
        let (spaces, truncated) = if db_same_root {
            (Vec::new(), false)
        } else {
            let db_opts = CompareOptions {
                max_differences: remaining,
                samples_per_space: opts.samples_per_space,
                include_pages: false,
            };
            diff_trees(snap, root_a, root_b, &db_opts)?
        };
        remaining = remaining.saturating_sub(counted_diffs(&spaces));
        any_truncated |= truncated;
        let db_identical = spaces.is_empty() && !truncated;
        if db_oid == POSTGRES_DATABASE_OID {
            main_spaces = spaces;
            main_identical = db_identical;
        } else {
            extra_databases.push(DatabaseCompareDiff {
                db_oid,
                root_a,
                root_b,
                same_root: db_same_root,
                identical: db_identical,
                spaces,
                truncated,
            });
        }
    }

    let identical = main_identical && extra_databases.iter().all(|d| d.identical) && !any_truncated;

    let (mut shared_pages, mut exclusive_pages_a, mut exclusive_pages_b) = (None, None, None);
    if opts.include_pages {
        if extra_databases.is_empty() {
            let roots = [
                NamedRoot { label: format!("branch {}", ra.name), root: ra.data_root },
                NamedRoot { label: format!("branch {}", rb.name), root: rb.data_root },
            ];
            let t = trace(snap, snap.page_count(), &roots, true)?;
            if t.roots.len() != 2 {
                return Err(PgError::internal("page trace returned an unexpected number of roots"));
            }
            let ex_a = t.roots[0].exclusive_pages;
            let ex_b = t.roots[1].exclusive_pages;
            shared_pages = Some(t.reachable.len().saturating_sub(ex_a).saturating_sub(ex_b));
            exclusive_pages_a = Some(ex_a);
            exclusive_pages_b = Some(ex_b);
        } else {
            let branch_roots = |rec: &BranchRecord| {
                let mut roots = vec![NamedRoot { label: format!("branch {}", rec.name), root: rec.data_root }];
                for d in &rec.extra_databases {
                    roots.push(NamedRoot { label: format!("branch {} db {}", rec.name, d.db_oid), root: d.root });
                }
                roots
            };
            let page_count = snap.page_count();
            let reach_a = trace(snap, page_count, &branch_roots(&ra), false)?.reachable;
            let reach_b = trace(snap, page_count, &branch_roots(&rb), false)?.reachable;
            let mut shared = 0u64;
            for pid in 1..=page_count {
                let id = PageId(pid);
                if reach_a.contains(id) && reach_b.contains(id) {
                    shared += 1;
                }
            }
            shared_pages = Some(shared);
            exclusive_pages_a = Some(reach_a.len().saturating_sub(shared));
            exclusive_pages_b = Some(reach_b.len().saturating_sub(shared));
        }
    }

    Ok(CompareReport {
        a: CompareSide { id: ra.id, name: ra.name.clone(), root: ra.data_root, head_seq: ra.head_seq },
        b: CompareSide { id: rb.id, name: rb.name.clone(), root: rb.data_root, head_seq: rb.head_seq },
        same_root,
        identical,
        spaces: main_spaces,
        truncated: any_truncated,
        a_is_parent_of_b: rb.parent == Some(ra.id),
        b_is_parent_of_a: ra.parent == Some(rb.id),
        shared_pages,
        exclusive_pages_a,
        exclusive_pages_b,
        extra_databases,
    })
}

// CONTRACT
/// Changes of one key space since a fork point.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SpaceChanges {
    pub space: SpaceKind,
    pub added: u64,
    pub removed: u64,
    pub changed: u64,
    /// `change` is `added`, `removed` or `changed`.
    pub samples: Vec<KeyDiffSample>,
}

// CONTRACT
/// One branch of a [`SinceForkReport`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SinceForkSide {
    pub branch: CompareSide,
    pub spaces: Vec<SpaceChanges>,
}

/// Per-database changes since a fork point for extra logical databases (`db_oid != 5`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DatabaseSinceForkDiff {
    pub db_oid: Oid,
    pub a_spaces: Vec<SpaceChanges>,
    pub b_spaces: Vec<SpaceChanges>,
    pub both: Vec<(SpaceKind, u64)>,
    pub truncated: bool,
}

// CONTRACT
/// What each of two branches changed since one was forked from the other. No merge claim: a key
/// counted on both sides was touched by both, whether or not the results agree.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SinceForkReport {
    /// Name of the branch whose fork point is the common starting state.
    pub forked: String,
    pub fork_seq: CommitSeq,
    pub a: SinceForkSide,
    pub b: SinceForkSide,
    /// Keys changed on both sides, per space (empty spaces omitted).
    pub both: Vec<(SpaceKind, u64)>,
    /// `max_differences` was hit on some side: all counts are lower bounds.
    pub truncated: bool,
    /// Per-database changes since the fork for extra logical databases (`db_oid != 5`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_databases: Vec<DatabaseSinceForkDiff>,
}

/// Compare branches `a` and `b` with the state one of them was forked from the other in, across
/// every logical database. Errors: 55000 when neither was forked from the other, or the fork point
/// is missing or released. `opts.include_pages` does not apply.
pub fn compare_since_fork(
    snap: &Snapshot,
    a: &BranchRef,
    b: &BranchRef,
    opts: &CompareOptions,
) -> Result<SinceForkReport> {
    let dir = snap.directory();
    let ra = directory::resolve(&dir, a)?;
    let rb = directory::resolve(&dir, b)?;
    // The fork of `child` from `source`. A record too old to know it names the source as parent.
    let forked_from = |child: &BranchRecord, source: &BranchRecord| match child.fork_status() {
        _ if child.id == source.id => None,
        ForkStatus::Recorded(f) if f.source == source.id => Some(f.seq),
        ForkStatus::NotRecorded if child.parent == Some(source.id) => Some(CommitSeq(0)),
        _ => None,
    };
    let child = match (forked_from(&ra, &rb), forked_from(&rb, &ra)) {
        // Each was reset to the other at some time: the later fork is the common state.
        (Some(x), Some(y)) if x >= y => &ra,
        (_, Some(_)) => &rb,
        (Some(_), None) => &ra,
        (None, None) => {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("neither of branches \"{}\" and \"{}\" was forked from the other", ra.name, rb.name),
            ));
        }
    };
    let (fork, _base, databases) = history::retained_fork(child)?;

    let mut db_oids = BTreeSet::new();
    db_oids.insert(POSTGRES_DATABASE_OID);
    for d in &databases {
        db_oids.insert(d.db_oid);
    }
    for d in &ra.extra_databases {
        db_oids.insert(d.db_oid);
    }
    for d in &rb.extra_databases {
        db_oids.insert(d.db_oid);
    }

    let mut main_a_spaces = Vec::new();
    let mut main_b_spaces = Vec::new();
    let mut main_both = Vec::new();
    let mut extra_databases = Vec::new();
    let mut any_truncated = false;
    let mut remaining = opts.max_differences;

    for db_oid in db_oids {
        let base_root = fork.database_root(db_oid).unwrap_or(PageId::NONE);
        let root_a = ra.database_root(db_oid).unwrap_or(PageId::NONE);
        let root_b = rb.database_root(db_oid).unwrap_or(PageId::NONE);
        let side_opts = CompareOptions {
            max_differences: remaining,
            samples_per_space: opts.samples_per_space,
            include_pages: false,
        };
        let mut a_keys: BTreeSet<Vec<u8>> = BTreeSet::new();
        let (a_spaces, a_truncated) = walk_diff(snap, base_root, root_a, &side_opts, &mut |key| {
            a_keys.insert(key.to_vec());
        })?;
        remaining = remaining.saturating_sub(counted_diffs(&a_spaces));
        let b_opts = CompareOptions {
            max_differences: remaining,
            samples_per_space: opts.samples_per_space,
            include_pages: false,
        };
        let mut both: BTreeMap<SpaceKind, u64> = BTreeMap::new();
        let (b_spaces, b_truncated) = walk_diff(snap, base_root, root_b, &b_opts, &mut |key| {
            if a_keys.contains(key) {
                *both.entry(SpaceKind::of_key(key)).or_default() += 1;
            }
        })?;
        remaining = remaining.saturating_sub(counted_diffs(&b_spaces));
        let db_truncated = a_truncated || b_truncated;
        any_truncated |= db_truncated;
        if db_oid == POSTGRES_DATABASE_OID {
            main_a_spaces = a_spaces;
            main_b_spaces = b_spaces;
            main_both = both.into_iter().collect();
        } else {
            extra_databases.push(DatabaseSinceForkDiff {
                db_oid,
                a_spaces: a_spaces.into_iter().map(changes_from_fork).collect(),
                b_spaces: b_spaces.into_iter().map(changes_from_fork).collect(),
                both: both.into_iter().collect(),
                truncated: db_truncated,
            });
        }
    }

    let side = |rec: &BranchRecord, spaces: Vec<SpaceDiff>| SinceForkSide {
        branch: CompareSide { id: rec.id, name: rec.name.clone(), root: rec.data_root, head_seq: rec.head_seq },
        spaces: spaces.into_iter().map(changes_from_fork).collect(),
    };
    Ok(SinceForkReport {
        forked: child.name.clone(),
        fork_seq: fork.seq,
        a: side(&ra, main_a_spaces),
        b: side(&rb, main_b_spaces),
        both: main_both,
        truncated: any_truncated,
        extra_databases,
    })
}

/// Reword a diff whose `a` side is the fork point and whose `b` side is the branch.
fn changes_from_fork(diff: SpaceDiff) -> SpaceChanges {
    let mut samples = diff.samples;
    for sample in &mut samples {
        sample.change = match sample.change.as_str() {
            "only_in_a" => "removed".to_string(),
            "only_in_b" => "added".to_string(),
            _ => "changed".to_string(),
        };
    }
    SpaceChanges {
        space: diff.space,
        added: diff.only_in_b,
        removed: diff.only_in_a,
        changed: diff.changed,
        samples,
    }
}

#[cfg(test)]
#[path = "compare_tests.rs"]
mod tests;
