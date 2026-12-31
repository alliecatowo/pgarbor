//! `LockManager`: acquire/release/wait (TXN-09, TXN-10). Lease CORE-09 (opus).
//!
//! # Concurrency architecture
//! - **Per-session fast path for weak `Relation` locks** (modeled after PG 18.7
//!   `FP_LOCK_SLOTS_PER_BACKEND` / `FastPathStrongRelationLocks` in `storage/lmgr/lock.c`):
//!   transaction-scoped `AccessShare`, `RowShare`, and `RowExclusive` locks on `LockTag::Relation`
//!   live in 64 cache-line-aligned per-session buckets (`fp[b]`), gated by 1024 atomic strong-lock
//!   refcounts (`strong_rel_refs`). When a strong mode (`ShareUpdateExclusive`..`AccessExclusive`)
//!   is requested on a relation, it bumps `strong_rel_refs[h]` with `SeqCst` fencing and transfers
//!   every matching weak grant from `fp[0..64]` into the heavyweight shard before checking conflicts.
//! - **64 cache-line-aligned heavyweight lock shards (`shards[0..64]`)** indexed by `LockTag`, so
//!   concurrent row (`LockTag::Key`) locks and releases proceed in parallel with zero global lock.
//! - **Auxiliary table (`aux`)** holding wait/deadlock/advisory state (`waiting_on`, `serving`,
//!   `session_txn`, `advisory`), skipped completely on non-conflicting acquire and release paths.
//!
//! # Strict global lock order
//! `aux` -> `shards[0..64]` (ascending) -> `fp[0..64]` (ascending) -> `WaitSlot.status`.
//!
//! # Conflict rule (PG lock.c LockCheckConflicts + ProcSleep queue rules)
//! Same as PG:
//! 1. Request (session S, mode M) on tag T conflicts with no granted mode held by another session;
//! 2. Conflicts with no waiter queued ahead on T (except row modes skip rule 2; holding a lock
//!    that a waiter W waits for jumps ahead of W, or returns immediate 40P01 if W holds a lock
//!    conflicting with M on non-row modes).
//!
//! Wake-up race rule: a Granted waiter that then times out must observe Granted first (check slot
//! status before evaluating timeouts) — a granted lock is never silently dropped.
use crate::error;
use crate::locks::balance::Balance;
use crate::locks::deadlock::{self, Verdict, WaitForEdge};
use crate::locks::mode::LockMode;
use crate::locks::table::{
    Grant, KeyWait, LockEntry, LockInfo, LockScope, LockTable, LockTagInfo, WaitSlot, WaitStatus,
    Waiter,
};
use crate::locks::tag::LockTag;
use crate::session::{SessionShared, WaitEvent};
use crate::types::{AcquireResult, SessionId, SubXactId, WaitLimits, WaitPolicy};
use pgarbor_common::time::{Instant, SystemTime, UNIX_EPOCH};
use pgarbor_common::{PgError, Result, TxnId};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Fast non-cryptographic hasher for internal lock-table maps (eliminates SipHash-1-3 overhead).
#[derive(Clone, Copy, Debug, Default)]
struct FxBuildHasher;

#[derive(Default)]
struct FxHasher(u64);

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

impl FxHasher {
    #[inline]
    fn add_word(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let w = u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
                bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            self.add_word(w);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let w = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64;
            self.add_word(w);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.add_word(b as u64);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_word(i as u64);
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_word(i as u64);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }
    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.add_word(i as u64);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher::default()
    }
}

type FxMap<K, V> = HashMap<K, V, FxBuildHasher>;
type FxSet<K> = HashSet<K, FxBuildHasher>;

/// Interrupt poll period of a lock wait.
const POLL: Duration = Duration::from_millis(100);

/// Number of heavyweight lock shards and fast-path session buckets (must stay 64 for `u64` mask).
const LOCK_SHARDS: usize = 64;
const FP_BUCKETS: usize = 64;
const STRONG_REL_BUCKETS: usize = 1024;

#[inline]
fn hash_u64<T: Hash>(v: &T) -> u64 {
    let mut h = FxHasher::default();
    v.hash(&mut h);
    h.finish()
}

#[inline]
fn shard_of(tag: &LockTag) -> usize {
    (hash_u64(tag) as usize) & (LOCK_SHARDS - 1)
}

#[inline]
fn fp_bucket_of(session: SessionId) -> usize {
    let x = (session.0 as u32).wrapping_mul(0x9E37_79B1);
    (x >> 26) as usize & (FP_BUCKETS - 1)
}

#[inline]
fn strong_rel_bucket(tag: &LockTag) -> Option<usize> {
    match tag {
        LockTag::Relation { branch, database, relid } => {
            let mut h = (*relid as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            h ^= (*database as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            h ^= u64::from_le_bytes([
                branch.0[0], branch.0[1], branch.0[2], branch.0[3],
                branch.0[4], branch.0[5], branch.0[6], branch.0[7],
            ]);
            h ^= h >> 30;
            Some((h as usize) & (STRONG_REL_BUCKETS - 1))
        }
        _ => None,
    }
}

#[inline]
fn is_weak_rel_mode(mode: LockMode) -> bool {
    matches!(mode, LockMode::AccessShare | LockMode::RowShare | LockMode::RowExclusive)
}

#[inline]
fn is_strong_rel_mode(mode: LockMode) -> bool {
    matches!(
        mode,
        LockMode::ShareUpdateExclusive
            | LockMode::Share
            | LockMode::ShareRowExclusive
            | LockMode::Exclusive
            | LockMode::AccessExclusive
    )
}

#[inline]
fn is_weak_rel_lock(tag: &LockTag, scope: LockScope, mode: LockMode) -> bool {
    matches!(tag, LockTag::Relation { .. })
        && matches!(scope, LockScope::Transaction { .. })
        && is_weak_rel_mode(mode)
}

#[inline]
fn is_strong_rel_lock(tag: &LockTag, mode: LockMode) -> bool {
    matches!(tag, LockTag::Relation { .. }) && is_strong_rel_mode(mode)
}

#[derive(Clone, Debug)]
struct FastGrant {
    tag: LockTag,
    scope: LockScope,
    mode: LockMode,
    count: u32,
    granted_unix_ms: u64,
}

#[derive(Debug, Default)]
struct FpState {
    grants: FxMap<SessionId, Vec<FastGrant>>,
    /// Bit `s` is set iff `session` currently holds at least one grant in `shards[s]`.
    held_shards: FxMap<SessionId, u64>,
}

#[repr(align(128))]
#[derive(Debug, Default)]
struct FastPathBucket {
    state: Mutex<FpState>,
}

/// Fast representation of the heavyweight tags held by one session inside a single shard:
/// avoids allocating a `HashSet` for the dominant single-row lock case.
#[derive(Debug)]
enum HeldTags {
    One(LockTag),
    Many(FxSet<LockTag>),
}

impl HeldTags {
    #[inline]
    fn insert(&mut self, tag: LockTag) {
        match self {
            HeldTags::One(existing) if *existing == tag => {}
            HeldTags::One(_) => {
                let prev = std::mem::replace(self, HeldTags::Many(FxSet::default()));
                if let (HeldTags::One(a), HeldTags::Many(set)) = (prev, self) {
                    set.insert(a);
                    set.insert(tag);
                }
            }
            HeldTags::Many(set) => {
                set.insert(tag);
            }
        }
    }

    #[inline]
    fn remove(&mut self, tag: &LockTag) -> bool {
        match self {
            HeldTags::One(existing) => existing == tag,
            HeldTags::Many(set) => {
                set.remove(tag);
                set.is_empty()
            }
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            HeldTags::One(_) => false,
            HeldTags::Many(set) => set.is_empty(),
        }
    }

    fn iter<'a>(&'a self) -> Box<dyn Iterator<Item = &'a LockTag> + 'a> {
        match self {
            HeldTags::One(t) => Box::new(std::iter::once(t)),
            HeldTags::Many(set) => Box::new(set.iter()),
        }
    }
}

#[derive(Debug, Default)]
struct ShardTable {
    entries: FxMap<LockTag, LockEntry>,
    held_by: FxMap<SessionId, HeldTags>,
}

#[repr(align(128))]
#[derive(Debug, Default)]
struct LockShard {
    table: Mutex<ShardTable>,
}

#[derive(Debug, Default)]
struct AuxTable {
    waiting_on: HashMap<SessionId, (LockTag, Arc<WaitSlot>)>,
    serving: HashMap<SessionId, SessionId>,
    session_txn: HashMap<SessionId, TxnId>,
    advisory: HashMap<SessionId, Balance>,
}

/// Cacheline-padded strong-relation refcount slot so concurrent weak/strong relation checks
/// never false-share a cache line across cores.
#[repr(align(128))]
#[derive(Debug, Default)]
struct AlignedAtomicU32(AtomicU32);

/// RAII guard owning one reference in `strong_rel_refs[bucket]`. Decrements on drop unless
/// `commit()` transfers ownership to a newly inserted strong `Grant` or `Waiter`.
struct StrongRefGuard<'a> {
    refs: Option<&'a AtomicU32>,
}

impl<'a> StrongRefGuard<'a> {
    fn acquire(mgr: &'a LockManager, tag: &LockTag, mode: LockMode) -> Self {
        if is_strong_rel_mode(mode)
            && let Some(bucket) = strong_rel_bucket(tag)
        {
            let r = &mgr.strong_rel_refs[bucket].0;
            r.fetch_add(1, Ordering::SeqCst);
            std::sync::atomic::fence(Ordering::SeqCst);
            StrongRefGuard { refs: Some(r) }
        } else {
            StrongRefGuard { refs: None }
        }
    }

    fn commit(&mut self) {
        self.refs = None;
    }
}

impl Drop for StrongRefGuard<'_> {
    fn drop(&mut self) {
        if let Some(r) = self.refs.take() {
            r.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

// CONTRACT
#[derive(Debug)]
pub struct LockManager {
    shards: Box<[LockShard]>,
    fp: Box<[FastPathBucket]>,
    strong_rel_refs: Box<[AlignedAtomicU32]>,
    aux: Mutex<AuxTable>,
    /// Mirror of `aux.session_txn.len() + aux.advisory.len()` so `release_txn` skips `aux` when 0.
    aux_active: AtomicUsize,
    /// Mirror of `aux.advisory.len()` so `advisory_*` fast-skip `aux` on every normal commit/query.
    advisory_active: AtomicUsize,
    /// `max_locks_per_transaction` Postmaster GUC (PG default `64`).
    max_locks_per_transaction: AtomicUsize,
    pub(crate) yielding: crate::autovacuum::Yielding,
}

impl Default for LockManager {
    fn default() -> Self {
        Self::new()
    }
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn lock_slot(slot: &WaitSlot) -> MutexGuard<'_, WaitStatus> {
    slot.status.lock().unwrap_or_else(|e| e.into_inner())
}

fn check_mode(tag: &LockTag, mode: LockMode) -> Result<()> {
    let is_key = matches!(tag, LockTag::Key { .. });
    if is_key != mode.is_row_mode() {
        return Err(error::internal(format!(
            "lock mode {:?} is not valid for this kind of lock tag",
            mode
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Table-level logic (no threads, no waiting): testable on a bare `LockTable`.
// ---------------------------------------------------------------------------------------------

fn held_by_others(granted: &[Grant], session: SessionId, mode: LockMode) -> Result<bool> {
    for g in granted {
        if g.session != session && mode.conflicts_with(g.mode)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn held_by_self(granted: &[Grant], session: SessionId, mode: LockMode) -> Result<bool> {
    for g in granted {
        if g.session == session && mode.conflicts_with(g.mode)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Debug, PartialEq, Eq)]
enum Join {
    Grant,
    Wait(usize),
    Deadlock(usize),
}

fn join(entry: &LockEntry, session: SessionId, mode: LockMode) -> Result<Join> {
    let free = !held_by_others(&entry.granted, session, mode)?;
    if free && mode.is_row_mode() {
        return Ok(Join::Grant);
    }
    let mut behind = false;
    for (i, w) in entry.waiters.iter().enumerate() {
        if w.session == session {
            continue;
        }
        if held_by_self(&entry.granted, session, w.mode)? {
            if !mode.is_row_mode() && held_by_self(&entry.granted, w.session, mode)? {
                return Ok(Join::Deadlock(i));
            }
            return Ok(if free && !behind { Join::Grant } else { Join::Wait(i) });
        }
        behind |= mode.conflicts_with(w.mode)?;
    }
    Ok(if free && !behind { Join::Grant } else { Join::Wait(entry.waiters.len()) })
}

fn process_of_serving(serving: &HashMap<SessionId, SessionId>, mut id: SessionId) -> SessionId {
    for _ in 0..serving.len() {
        let Some(caller) = serving.get(&id) else { break };
        id = *caller;
    }
    id
}

fn simple_deadlock(
    serving: &HashMap<SessionId, SessionId>,
    tag: &LockTag,
    session: SessionId,
    scope: LockScope,
    mode: LockMode,
    w: &Waiter,
) -> Result<PgError> {
    let txn = |s: LockScope| match s {
        LockScope::Transaction { txn, .. } => Some(txn),
        LockScope::Session => None,
    };
    let (me, other) = (process_of_serving(serving, session), process_of_serving(serving, w.session));
    let edge = |waiter, blocker, mode, blocker_txn| WaitForEdge {
        waiter,
        blocker,
        tag: tag.clone(),
        mode,
        blocker_txn,
        soft: false,
    };
    deadlock::deadlock_error(&[
        edge(me, other, mode, txn(w.scope)),
        edge(other, me, w.mode, txn(scope)),
    ])
}

fn grantable(
    granted: &[Grant],
    ahead: &VecDeque<Waiter>,
    session: SessionId,
    mode: LockMode,
) -> Result<bool> {
    if held_by_others(granted, session, mode)? {
        return Ok(false);
    }
    for w in ahead {
        if w.session != session && mode.conflicts_with(w.mode)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn tag_info(tag: &LockTag, locktype: &'static str) -> LockTagInfo {
    let (relation, classid, objid, objsubid) = match tag {
        LockTag::Relation { relid, .. } => (Some(*relid), None, None, None),
        LockTag::Key { .. } => (tag.key_relation(), None, None, None),
        LockTag::Advisory { key1, key2, field4, .. } => {
            (None, Some(*key1), Some(*key2), Some(i32::from(*field4)))
        }
        LockTag::Object { classid, objid, objsubid, .. } => {
            (None, Some(*classid), Some(*objid), Some(*objsubid))
        }
        LockTag::VirtualTransaction { .. } => (None, None, None, None),
        LockTag::SpeculativeToken { token, .. } => (None, None, Some(*token), None),
    };
    let transaction = match tag {
        LockTag::VirtualTransaction { session, txn, .. } => Some((*session, *txn)),
        _ => None,
    };
    let xid = match tag {
        LockTag::SpeculativeToken { xid, .. } => Some(*xid),
        _ => None,
    };
    LockTagInfo {
        xid,
        locktype,
        database: tag.database(),
        relation,
        classid,
        objid,
        objsubid,
        transaction,
    }
}

enum Step {
    Granted,
    Fail(PgError),
    Deadlock,
    Sleep(Duration),
}

enum DeadlockOutcome {
    Clear,
    Granted,
    Victim(PgError),
}

type WokenWaiter = (SessionId, Arc<WaitSlot>);

impl LockManager {
    pub fn new() -> LockManager {
        let shards: Vec<LockShard> = std::iter::repeat_with(LockShard::default).take(LOCK_SHARDS).collect();
        let fp: Vec<FastPathBucket> = std::iter::repeat_with(FastPathBucket::default).take(FP_BUCKETS).collect();
        let strong_rel_refs: Vec<AlignedAtomicU32> =
            std::iter::repeat_with(AlignedAtomicU32::default).take(STRONG_REL_BUCKETS).collect();
        LockManager {
            shards: shards.into_boxed_slice(),
            fp: fp.into_boxed_slice(),
            strong_rel_refs: strong_rel_refs.into_boxed_slice(),
            aux: Mutex::new(AuxTable::default()),
            aux_active: AtomicUsize::new(0),
            advisory_active: AtomicUsize::new(0),
            max_locks_per_transaction: AtomicUsize::new(64),
            yielding: crate::autovacuum::Yielding::default(),
        }
    }

    /// Set `max_locks_per_transaction` (PG Postmaster GUC, default `64`, minimum `10`).
    pub fn set_max_locks_per_transaction(&self, limit: usize) {
        self.max_locks_per_transaction.store(limit.max(10), Ordering::Release);
    }

    /// Current `max_locks_per_transaction` setting.
    pub fn max_locks_per_transaction(&self) -> usize {
        self.max_locks_per_transaction.load(Ordering::Acquire)
    }

    /// Sizing hint for the shared lock table: `max_locks_per_transaction * (max_conns + max_prepared)`.
    pub fn lock_table_capacity(&self, max_conns: usize, max_prepared: usize) -> usize {
        self.max_locks_per_transaction().saturating_mul(max_conns.saturating_add(max_prepared))
    }

    #[inline]
    fn lock_aux(&self) -> MutexGuard<'_, AuxTable> {
        self.aux.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    fn update_aux_active(&self, aux: &AuxTable) {
        self.advisory_active
            .store(aux.advisory.len(), Ordering::Release);
        self.aux_active
            .store(aux.session_txn.len() + aux.advisory.len(), Ordering::Release);
    }

    #[inline]
    fn lock_shard(&self, s: usize) -> MutexGuard<'_, ShardTable> {
        self.shards[s].table.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    fn lock_fp(&self, b: usize) -> MutexGuard<'_, FpState> {
        self.fp[b].state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    fn dec_strong_rel(&self, tag: &LockTag, mode: LockMode) {
        if is_strong_rel_lock(tag, mode)
            && let Some(bucket) = strong_rel_bucket(tag)
        {
            self.strong_rel_refs[bucket].0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Record bit `s` in `fp[session].held_shards` (caller holds `shards[s]`).
    #[inline]
    fn mark_held_shard(&self, session: SessionId, s: usize) {
        let mut fp = self.lock_fp(fp_bucket_of(session));
        *fp.held_shards.entry(session).or_insert(0) |= 1u64 << s;
    }

    /// Clear bit `s` in `fp[session].held_shards` (caller holds `shards[s]`).
    #[inline]
    fn clear_held_shard(&self, session: SessionId, s: usize) {
        let mut fp = self.lock_fp(fp_bucket_of(session));
        if let Some(mask) = fp.held_shards.get_mut(&session) {
            *mask &= !(1u64 << s);
            if *mask == 0 {
                fp.held_shards.remove(&session);
            }
        }
    }
}

#[path = "manager_core.rs"]
mod manager_core;
#[path = "manager_lifecycle.rs"]
mod manager_lifecycle;
#[path = "manager_query.rs"]
mod manager_query;
#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;

#[cfg(test)]
mod capacity_tests {
    use super::*;

    #[test]
    fn max_locks_per_transaction_and_capacity_hint() {
        let mgr = LockManager::new();
        assert_eq!(mgr.max_locks_per_transaction(), 64);
        assert_eq!(mgr.lock_table_capacity(100, 0), 6_400);
        assert_eq!(mgr.lock_table_capacity(100, 25), 8_000);

        mgr.set_max_locks_per_transaction(1);
        assert_eq!(mgr.max_locks_per_transaction(), 10);
        assert_eq!(mgr.lock_table_capacity(50, 10), 600);

        mgr.set_max_locks_per_transaction(128);
        assert_eq!(mgr.max_locks_per_transaction(), 128);
        assert_eq!(mgr.lock_table_capacity(usize::MAX, 1), usize::MAX);
    }
}
