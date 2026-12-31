//! `BranchRecord`: the value stored under directory key `B` + branch_id (ARCHITECTURE §6).
//! Lease BR-01 (`encode`, `decode` live in `record_codec.rs`). Everything else here is implemented.
//!
//! # Byte format (CONTRACT, little-endian, no padding)
//!
//! ```text
//! off  len  field
//! 0    1    record_version: 1, or 2 when the fork section below is present
//! 1    16   id
//! 17   1    state: 0 = Active, 1 = Deleted
//! 18   1    flags: bit0 = has_parent, bit1 = roots_retained (Deleted only; see below); other bits 0
//! 19   16   parent id (all zero when !has_parent)
//! 35   8    data_root (PageId; 0 = empty tree) — the "postgres" database (oid 5) tree
//! 43   8    created_at_seq (CommitSeq of the commit that created the branch)
//! 51   8    head_seq (CommitSeq of the last commit that changed any root of this branch)
//! 59   8    created_unix_ms
//! 67   8    updated_unix_ms (last root/name/state change)
//! 75   8    generation (starts at 1; +1 on every reset, delete and restore)
//! 83   8    deleted_at_seq (0 when Active)
//! 91   8    deleted_unix_ms (0 when Active)
//! 99   2    name_len (u16), then name_len bytes UTF-8 name
//! ..   4    snapshot_count (u32), then per snapshot:
//!             2 label_len (u16) | label bytes | 8 root | 8 created_seq | 8 created_unix_ms | 1 kind
//! ..   4    database_count (u32), then per extra database:
//!             4 db_oid (u32) | 8 root
//! ..        version 2 only: the fork point of the branch, then one per snapshot (snapshot order), each:
//!             1 tag: 0 = not recorded, 1 = retained, 2 = released
//!             tags 1 and 2: 16 source branch id | 8 seq | 8 unix_ms
//!             tag 1: 8 root | 4 database_count (u32) | per extra database: 4 db_oid | 8 root
//!             tag 2: 8 released_unix_ms
//! end       no trailing bytes allowed
//! ```
//!
//! Version 2 is version 1 plus the fork section (amendment pgarbor-branches-04). `encode` writes
//! version 1 whenever no fork point is recorded, so a file without branches is unchanged and both
//! versions are read forever. Binaries that know only version 1 refuse a version 2 record, which
//! they must: their `compact` would drop the pages of a fork point they cannot see.
//!
//! Decoding rules (each violation → XX001 via `error::directory_corrupt("<reason>")`, never panic):
//! 1. empty input → "empty branch record"; version not 1 or 2 → `error::unsupported_record_format(v)`;
//! 2. truncated anywhere → "truncated branch record";
//! 3. state byte > 1, unknown flag bits, has_parent=0 with non-zero parent bytes,
//!    snapshot kind > 2, non-UTF-8 name/label, trailing bytes → "invalid branch record: <what>";
//! 4. Active with deleted_at_seq != 0, or roots_retained set while Active → invalid;
//! 5. extra database oid == 5 (`POSTGRES_DATABASE_OID`) or duplicated oid → invalid, also inside a
//!    fork point; an unknown fork tag, a fork point without a parent, or a retained fork point on a
//!    tombstone whose roots were dropped → invalid;
//! 6. `decode(encode(r)) == r` for every record satisfying `BranchRecord::validate`.
//!
//! Deleted branches: `roots_retained = true` means the tombstone still holds its roots (restorable;
//! `BranchRootResolver` keeps them live). `false` means the roots were dropped: `data_root` = 0,
//! no snapshots, no databases.
//!
//! Multiple PostgreSQL databases per branch (RFC 001 §9 "one branch may hold multiple logical PG
//! databases"): each database is its OWN data tree. `data_root` is database oid 5 ("postgres"),
//! which ALSO holds cluster-shared catalog rows (roles, pg_database) in v1. `extra_databases`
//! (always empty in v1) is reserved for CREATE DATABASE; reading it is supported now so the format
//! never needs a version bump for it. See `contracts/crates/pgarbor-branches.md` §Databases.
use pgarbor_common::{BranchId, CommitSeq, Oid, PageId};

#[path = "record_codec.rs"]
mod record_codec;
pub use record_codec::corrupt;

/// Record format version without fork points; still written for records that have none.
pub const RECORD_FORMAT_VERSION_V1: u8 = 1;
/// Current (highest) record format version: version 1 plus the fork section.
pub const RECORD_FORMAT_VERSION: u8 = 2;
/// PostgreSQL's `postgres` database OID (pg_database.oid in a fresh PG18 cluster).
pub const POSTGRES_DATABASE_OID: Oid = 5;
/// Per-branch named snapshot limit (54000 beyond it).
pub const MAX_SNAPSHOTS_PER_BRANCH: usize = 1024;

pub const FLAG_HAS_PARENT: u8 = 0x01;
pub const FLAG_ROOTS_RETAINED: u8 = 0x02;

// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchState {
    Active,
    Deleted,
}

impl BranchState {
    pub fn as_str(&self) -> &'static str {
        match self {
            BranchState::Active => "active",
            BranchState::Deleted => "deleted",
        }
    }
}

// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    /// `pgarbor branch snapshot <branch> <label>` (kind byte 0).
    User,
    /// Created by `reset` with `recovery_snapshot` (kind byte 1).
    ResetRecovery,
    /// Copied from the source branch at create (`copy_snapshots`) or export (kind byte 2).
    Inherited,
}

impl SnapshotKind {
    pub fn to_byte(self) -> u8 {
        match self {
            SnapshotKind::User => 0,
            SnapshotKind::ResetRecovery => 1,
            SnapshotKind::Inherited => 2,
        }
    }
    pub fn from_byte(b: u8) -> Option<SnapshotKind> {
        match b {
            0 => Some(SnapshotKind::User),
            1 => Some(SnapshotKind::ResetRecovery),
            2 => Some(SnapshotKind::Inherited),
            _ => None,
        }
    }
}

// CONTRACT
/// A named, immutable root kept alive by the branch (BRANCH-06).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct NamedSnapshot {
    pub label: String,
    /// Root of the "postgres" database tree at snapshot time.
    pub root: PageId,
    pub created_seq: CommitSeq,
    pub created_unix_ms: u64,
    pub kind: SnapshotKind,
    /// Fork point of the branch when the snapshot was taken, so that resetting to the snapshot also
    /// brings back the state its changes are measured from. `None` when it was not known.
    pub fork: Option<ForkPoint>,
}

// CONTRACT
/// An additional logical database's tree (reserved for CREATE DATABASE; empty in v1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DatabaseRoot {
    pub db_oid: Oid,
    pub root: PageId,
}

// CONTRACT
/// The state a branch started from (amendment pgarbor-branches-04): what "changed since the fork" is
/// measured against. Set when the branch is created and again when it is reset to its parent or to
/// another branch.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ForkPoint {
    /// The branch the state was taken from (the parent, except after a reset to another branch).
    pub source: BranchId,
    /// Commit that made the fork. Nothing the source committed after it is part of the fork point.
    pub seq: CommitSeq,
    pub unix_ms: u64,
    pub base: ForkBase,
}

// CONTRACT
/// Whether the data of a [`ForkPoint`] is still in the file.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkBase {
    /// The roots are kept alive by the branch and can be read.
    Retained { root: PageId, databases: Vec<DatabaseRoot> },
    /// The user gave the space back (`ops::release_fork`); only the facts of the fork remain.
    Released { released_unix_ms: u64 },
}

// CONTRACT
/// What is known about where a branch was forked ([`BranchRecord::fork_status`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForkStatus {
    /// The branch has no parent.
    NoParent,
    /// The branch was first changed by a PGArbor version that did not record fork points.
    NotRecorded,
    /// Recorded; `ForkPoint::base` says whether the data is still there.
    Recorded(ForkPoint),
}

impl ForkPoint {
    /// Root of logical database `db_oid` at the fork; `None` when released or when the database did
    /// not exist.
    pub fn database_root(&self, db_oid: Oid) -> Option<PageId> {
        match &self.base {
            ForkBase::Retained { root, .. } if db_oid == POSTGRES_DATABASE_OID => Some(*root),
            ForkBase::Retained { databases, .. } => databases.iter().find(|d| d.db_oid == db_oid).map(|d| d.root),
            ForkBase::Released { .. } => None,
        }
    }

    pub fn is_retained(&self) -> bool {
        matches!(self.base, ForkBase::Retained { .. })
    }

    /// Every root the fork point holds, for `BranchRootResolver::remap` (`live_roots` order).
    pub(crate) fn roots_mut(&mut self) -> Vec<&mut PageId> {
        match &mut self.base {
            ForkBase::Retained { root, databases } => {
                std::iter::once(root).chain(databases.iter_mut().map(|d| &mut d.root)).collect()
            }
            ForkBase::Released { .. } => Vec::new(),
        }
    }

    /// Append the non-NONE roots with their GC labels (`<prefix> fork point[ database <oid>]`).
    fn push_live_roots(&self, prefix: &str, out: &mut Vec<(String, PageId)>) {
        if let ForkBase::Retained { root, databases } = &self.base {
            if !root.is_none() {
                out.push((format!("{prefix} fork point"), *root));
            }
            for d in databases.iter().filter(|d| !d.root.is_none()) {
                out.push((format!("{prefix} fork point database {}", d.db_oid), d.root));
            }
        }
    }
}

// CONTRACT
/// One branch (ARCHITECTURE §6 field list plus the amendment `pgarbor-branches-01` fields:
/// `updated_unix_ms`, `generation`, `deleted_at_seq`, `deleted_unix_ms`, `roots_retained`,
/// `extra_databases`, typed snapshots; and `pgarbor-branches-04`: `fork`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BranchRecord {
    pub id: BranchId,
    pub name: String,
    pub state: BranchState,
    pub parent: Option<BranchId>,
    pub data_root: PageId,
    pub created_at_seq: CommitSeq,
    pub head_seq: CommitSeq,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    /// Bumped by reset/delete/restore. pgarbor-core captures it at transaction start and refuses
    /// to commit onto a record whose generation changed (never apply an overlay to a foreign root).
    pub generation: u64,
    pub deleted_at_seq: CommitSeq,
    pub deleted_unix_ms: u64,
    pub roots_retained: bool,
    pub snapshots: Vec<NamedSnapshot>,
    pub extra_databases: Vec<DatabaseRoot>,
    /// The stored fork point. Read it through [`BranchRecord::fork_status`], which also covers
    /// records of older files.
    pub fork: Option<ForkPoint>,
}

impl BranchRecord {
    /// A fresh active record (generation 1, no snapshots, no extra databases, no fork point).
    pub fn new_active(
        id: BranchId,
        name: &str,
        parent: Option<BranchId>,
        data_root: PageId,
        seq: CommitSeq,
        now_unix_ms: u64,
    ) -> BranchRecord {
        BranchRecord {
            id,
            name: name.to_string(),
            state: BranchState::Active,
            parent,
            data_root,
            created_at_seq: seq,
            head_seq: seq,
            created_unix_ms: now_unix_ms,
            updated_unix_ms: now_unix_ms,
            generation: 1,
            deleted_at_seq: CommitSeq(0),
            deleted_unix_ms: 0,
            roots_retained: false,
            snapshots: Vec::new(),
            extra_databases: Vec::new(),
            fork: None,
        }
    }

    /// Where this branch was forked. A record of an older file has no stored fork point, but as long
    /// as nothing was committed to the branch since it was created, its own roots still are the fork
    /// point.
    pub fn fork_status(&self) -> ForkStatus {
        let Some(parent) = self.parent else { return ForkStatus::NoParent };
        if let Some(f) = &self.fork {
            return ForkStatus::Recorded(f.clone());
        }
        if !self.holds_roots() || self.head_seq != self.created_at_seq {
            return ForkStatus::NotRecorded;
        }
        ForkStatus::Recorded(ForkPoint {
            source: parent,
            seq: self.created_at_seq,
            unix_ms: self.created_unix_ms,
            base: ForkBase::Retained { root: self.data_root, databases: self.extra_databases.clone() },
        })
    }

    /// The fork point of [`BranchRecord::fork_status`], if there is one. Everything that is about to
    /// replace the roots stores this first, so an older record keeps its fork point from then on.
    pub fn known_fork(&self) -> Option<ForkPoint> {
        match self.fork_status() {
            ForkStatus::Recorded(f) => Some(f),
            ForkStatus::NoParent | ForkStatus::NotRecorded => None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.state == BranchState::Active
    }

    /// Root of logical database `db_oid`: oid 5 → `data_root`; else the `extra_databases` entry.
    pub fn database_root(&self, db_oid: Oid) -> Option<PageId> {
        if db_oid == POSTGRES_DATABASE_OID {
            return Some(self.data_root);
        }
        self.extra_databases.iter().find(|d| d.db_oid == db_oid).map(|d| d.root)
    }

    /// Replace the root of database `db_oid`. Returns false (and changes nothing) when the
    /// database does not exist in this branch.
    pub fn set_database_root(&mut self, db_oid: Oid, root: PageId) -> bool {
        if db_oid == POSTGRES_DATABASE_OID {
            self.data_root = root;
            return true;
        }
        match self.extra_databases.iter_mut().find(|d| d.db_oid == db_oid) {
            Some(d) => {
                d.root = root;
                true
            }
            None => false,
        }
    }

    /// All non-NONE database tree roots currently owned by this branch (`data_root` +
    /// `extra_databases`), for pinning active readers under reclaim.
    pub fn database_root_ids(&self) -> Vec<PageId> {
        let mut out = Vec::with_capacity(1 + self.extra_databases.len());
        if !self.data_root.is_none() {
            out.push(self.data_root);
        }
        for d in &self.extra_databases {
            if !d.root.is_none() {
                out.push(d.root);
            }
        }
        out
    }

    pub fn snapshot(&self, label: &str) -> Option<&NamedSnapshot> {
        self.snapshots.iter().find(|s| s.label == label)
    }

    /// Every non-NONE root this record keeps alive, with GC labels:
    /// `branch <name>`, `branch <name> database <oid>`, `branch <name> snapshot <label>`, then the
    /// retained fork points (`branch <name> fork point`, `branch <name> snapshot <label> fork point`);
    /// for a retained tombstone the prefix is `deleted branch <name> (<id>)` instead of
    /// `branch <name>`. Dropped tombstones yield nothing.
    pub fn live_roots(&self) -> Vec<(String, PageId)> {
        let mut out = self.data_roots();
        out.extend(self.fork_roots());
        out
    }

    fn holds_roots(&self) -> bool {
        self.is_active() || self.roots_retained
    }

    fn root_label(&self) -> String {
        if self.is_active() {
            format!("branch {}", self.name)
        } else {
            format!("deleted branch {} ({})", self.name, self.id)
        }
    }

    /// The part of `live_roots` that is the branch's data: databases and snapshots.
    pub(crate) fn data_roots(&self) -> Vec<(String, PageId)> {
        let mut out = Vec::new();
        if !self.holds_roots() {
            return out;
        }
        let prefix = self.root_label();
        if !self.data_root.is_none() {
            out.push((prefix.clone(), self.data_root));
        }
        for d in &self.extra_databases {
            if !d.root.is_none() {
                out.push((format!("{prefix} database {}", d.db_oid), d.root));
            }
        }
        for s in &self.snapshots {
            if !s.root.is_none() {
                out.push((format!("{prefix} snapshot {}", s.label), s.root));
            }
        }
        out
    }

    /// The part of `live_roots` that is kept only to answer "what changed since the fork"
    /// (`ops::release_fork` gives it up).
    pub(crate) fn fork_roots(&self) -> Vec<(String, PageId)> {
        let mut out = Vec::new();
        if !self.holds_roots() {
            return out;
        }
        let prefix = self.root_label();
        if let Some(f) = &self.fork {
            f.push_live_roots(&prefix, &mut out);
        }
        for s in &self.snapshots {
            if let Some(f) = &s.fork {
                f.push_live_roots(&format!("{prefix} snapshot {}", s.label), &mut out);
            }
        }
        out
    }

    /// Structural invariants (the ones `decode` enforces) as an error message, `None` if valid.
    pub fn validate(&self) -> Option<String> {
        if self.name.len() > u16::MAX as usize {
            return Some("name too long".into());
        }
        if self.is_active() && (self.deleted_at_seq.0 != 0 || self.roots_retained) {
            return Some("active record with deletion fields".into());
        }
        if let Some(msg) = bad_database_list(&self.extra_databases) {
            return Some(msg);
        }
        for f in self.fork.iter().chain(self.snapshots.iter().filter_map(|s| s.fork.as_ref())) {
            if self.parent.is_none() {
                return Some("fork point without a parent".into());
            }
            if let ForkBase::Retained { databases, .. } = &f.base {
                if !self.is_active() && !self.roots_retained {
                    return Some("retained fork point on a dropped branch".into());
                }
                if let Some(msg) = bad_database_list(databases) {
                    return Some(msg);
                }
            }
        }
        None
    }
}

/// Why a database list is invalid (rule 5), `None` if it is fine.
fn bad_database_list(databases: &[DatabaseRoot]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    databases
        .iter()
        .find(|d| d.db_oid == POSTGRES_DATABASE_OID || !seen.insert(d.db_oid))
        .map(|d| format!("bad extra database oid {}", d.db_oid))
}

#[cfg(test)]
#[path = "record_tests.rs"]
mod tests;
