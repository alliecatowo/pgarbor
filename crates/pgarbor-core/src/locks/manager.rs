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
        let shards: Vec<LockShard> = (0..LOCK_SHARDS).map(|_| LockShard::default()).collect();
        let fp: Vec<FastPathBucket> = (0..FP_BUCKETS).map(|_| FastPathBucket::default()).collect();
        let strong_rel_refs: Vec<AlignedAtomicU32> =
            (0..STRONG_REL_BUCKETS).map(|_| AlignedAtomicU32::default()).collect();
        LockManager {
            shards: shards.into_boxed_slice(),
            fp: fp.into_boxed_slice(),
            strong_rel_refs: strong_rel_refs.into_boxed_slice(),
            aux: Mutex::new(AuxTable::default()),
            aux_active: AtomicUsize::new(0),
            advisory_active: AtomicUsize::new(0),
            yielding: crate::autovacuum::Yielding::default(),
        }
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

    /// Add one count of `(session, scope, mode)` on `tag` inside `shards[s]`.
    /// Returns `true` when a new `Grant` entry was created.
    fn add_grant_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        tag: &LockTag,
        session: SessionId,
        scope: LockScope,
        mode: LockMode,
    ) -> bool {
        let entry = st.entries.entry(tag.clone()).or_default();
        let newly = if let Some(g) = entry
            .granted
            .iter_mut()
            .find(|g| g.session == session && g.scope == scope && g.mode == mode)
        {
            g.count = g.count.saturating_add(1);
            false
        } else {
            entry.granted.push(Grant {
                session,
                scope,
                mode,
                count: 1,
                granted_unix_ms: unix_ms(),
            });
            true
        };
        match st.held_by.get_mut(&session) {
            Some(held) => held.insert(tag.clone()),
            None => {
                st.held_by.insert(session, HeldTags::One(tag.clone()));
                self.mark_held_shard(session, s);
            }
        }
        newly
    }

    fn forget_held_if_none_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        tag: &LockTag,
        session: SessionId,
    ) {
        let still = st
            .entries
            .get(tag)
            .is_some_and(|e| e.granted.iter().any(|g| g.session == session));
        if !still
            && let Some(tags) = st.held_by.get_mut(&session)
            && tags.remove(tag)
        {
            st.held_by.remove(&session);
            self.clear_held_shard(session, s);
        }
    }

    fn held_count_in(
        st: &ShardTable,
        session: SessionId,
        tag: &LockTag,
        mode: LockMode,
        scope: LockScope,
    ) -> u32 {
        st.entries
            .get(tag)
            .into_iter()
            .flat_map(|e| &e.granted)
            .filter(|g| g.session == session && g.mode == mode && g.scope == scope)
            .map(|g| g.count)
            .sum()
    }

    fn release_one_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        session: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) -> bool {
        let Some(entry) = st.entries.get_mut(tag) else {
            return false;
        };
        let Some(pos) = entry
            .granted
            .iter()
            .position(|g| g.session == session && g.scope == scope && g.mode == mode)
        else {
            return false;
        };
        if entry.granted[pos].count > 1 {
            entry.granted[pos].count -= 1;
        } else {
            let removed = entry.granted.remove(pos);
            self.dec_strong_rel(tag, removed.mode);
        }
        self.forget_held_if_none_in(s, st, tag, session);
        true
    }

    fn grant_waiters_in(
        &self,
        s: usize,
        st: &mut ShardTable,
        tag: &LockTag,
        woken: &mut Vec<WokenWaiter>,
    ) -> Result<()> {
        let queue = match st.entries.get_mut(tag) {
            Some(e) => std::mem::take(&mut e.waiters),
            None => return Ok(()),
        };
        let mut kept: VecDeque<Waiter> = VecDeque::with_capacity(queue.len());
        let mut iter = queue.into_iter();
        let mut failure: Option<PgError> = None;
        while let Some(w) = iter.next() {
            let granted = st.entries.get(tag).map(|e| e.granted.as_slice()).unwrap_or_default();
            match grantable(granted, &kept, w.session, w.mode) {
                Ok(true) => {
                    let newly = self.add_grant_in(s, st, tag, w.session, w.scope, w.mode);
                    // A promoted strong waiter keeps its refcount slot if newly created; if it
                    // merged into an existing grant, drop the duplicate refcount.
                    if !newly {
                        self.dec_strong_rel(tag, w.mode);
                    }
                    *lock_slot(&w.slot) = WaitStatus::Granted;
                    w.slot.cv.notify_all();
                    woken.push((w.session, w.slot));
                }
                Ok(false) => kept.push_back(w),
                Err(e) => {
                    kept.push_back(w);
                    kept.extend(iter.by_ref());
                    failure = Some(e);
                    break;
                }
            }
        }
        let empty = match st.entries.get_mut(tag) {
            Some(e) => {
                e.waiters = kept;
                e.is_empty()
            }
            None => false,
        };
        if empty {
            st.entries.remove(tag);
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn remove_matching_in(&self, s: usize, st: &mut ShardTable, session: SessionId, pred: &dyn Fn(&LockTag, &Grant) -> bool) -> (usize, Vec<LockTag>) {
        let Some(held) = st.held_by.remove(&session) else { return (0, Vec::new()); };
        let (mut removed, mut touched, mut remaining) = (0usize, Vec::new(), None::<HeldTags>);
        let release_tag = |tag: LockTag, st: &mut ShardTable, removed: &mut usize, touched: &mut Vec<LockTag>, remaining: &mut Option<HeldTags>| {
            let (mut n, mut still_held, mut has_waiters, mut empty) = (0usize, false, false, false);
            if let Some(e) = st.entries.get_mut(&tag) {
                let mut i = 0;
                while i < e.granted.len() {
                    if e.granted[i].session == session {
                        if pred(&tag, &e.granted[i]) {
                            let g = e.granted.swap_remove(i);
                            self.dec_strong_rel(&tag, g.mode);
                            n += 1;
                            continue;
                        }
                        still_held = true;
                    }
                    i += 1;
                }
                has_waiters = !e.waiters.is_empty();
                empty = e.is_empty();
            }
            *removed += n;
            if empty { st.entries.remove(&tag); } else if n > 0 && has_waiters { touched.push(tag.clone()); }
            if still_held {
                match remaining {
                    Some(rem) => rem.insert(tag),
                    None => *remaining = Some(HeldTags::One(tag)),
                }
            }
        };
        match held {
            HeldTags::One(tag) => release_tag(tag, st, &mut removed, &mut touched, &mut remaining),
            HeldTags::Many(set) => { for tag in set { release_tag(tag, st, &mut removed, &mut touched, &mut remaining); } }
        }
        match remaining {
            Some(rem) if !rem.is_empty() => { st.held_by.insert(session, rem); }
            _ => { self.clear_held_shard(session, s); }
        }
        (removed, touched)
    }

    fn release_matching_in(&self, s: usize, st: &mut ShardTable, session: SessionId, pred: &dyn Fn(&LockTag, &Grant) -> bool, woken: &mut Vec<WokenWaiter>) -> Result<usize> {
        let (removed, touched) = self.remove_matching_in(s, st, session, pred);
        let mut first_err = None;
        for tag in &touched {
            if let Err(e) = self.grant_waiters_in(s, st, tag, woken) { first_err.get_or_insert(e); }
        }
        match first_err { Some(e) => Err(e), None => Ok(removed) }
    }

    fn remove_waiter_in(&self, st: &mut ShardTable, tag: &LockTag, slot: &Arc<WaitSlot>) {
        if let Some(e) = st.entries.get_mut(tag) {
            let mut i = 0;
            while i < e.waiters.len() {
                if Arc::ptr_eq(&e.waiters[i].slot, slot) {
                    if let Some(w) = e.waiters.remove(i) {
                        self.dec_strong_rel(tag, w.mode);
                    }
                } else {
                    i += 1;
                }
            }
        }
    }

    fn clear_woken_aux(&self, aux: &mut AuxTable, woken: Vec<WokenWaiter>) {
        for (sid, slot) in woken {
            if let Some((_, cur)) = aux.waiting_on.get(&sid)
                && Arc::ptr_eq(cur, &slot)
            {
                aux.waiting_on.remove(&sid);
            }
        }
    }

    fn clear_woken(&self, woken: Vec<WokenWaiter>) {
        if woken.is_empty() {
            return;
        }
        let mut aux = self.lock_aux();
        self.clear_woken_aux(&mut aux, woken);
    }

    /// Transfer all weak fast-path grants for `tag` from `fp[0..64]` into `shards[s]`
    /// (caller holds `shards[s]`, and `strong_rel_refs[bucket]` is already `> 0`).
    fn transfer_fp_to_shard(&self, s: usize, st: &mut ShardTable, tag: &LockTag) {
        let bit = 1u64 << s;
        for b in 0..FP_BUCKETS {
            let mut fp = self.lock_fp(b);
            let mut touched_sessions: Vec<SessionId> = Vec::new();
            let mut moved: Vec<(SessionId, FastGrant)> = Vec::new();
            for (&sid, list) in fp.grants.iter_mut() {
                let mut i = 0;
                while i < list.len() {
                    if list[i].tag == *tag {
                        let fg = list.swap_remove(i);
                        moved.push((sid, fg));
                        if !touched_sessions.contains(&sid) {
                            touched_sessions.push(sid);
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            if moved.is_empty() {
                continue;
            }
            fp.grants.retain(|_, list| !list.is_empty());
            for (sid, fg) in moved {
                let entry = st.entries.entry(fg.tag.clone()).or_default();
                if let Some(g) = entry
                    .granted
                    .iter_mut()
                    .find(|g| g.session == sid && g.scope == fg.scope && g.mode == fg.mode)
                {
                    g.count = g.count.saturating_add(fg.count);
                    g.granted_unix_ms = g.granted_unix_ms.min(fg.granted_unix_ms);
                } else {
                    entry.granted.push(Grant {
                        session: sid,
                        scope: fg.scope,
                        mode: fg.mode,
                        count: fg.count,
                        granted_unix_ms: fg.granted_unix_ms,
                    });
                }
                match st.held_by.get_mut(&sid) {
                    Some(held) => held.insert(fg.tag),
                    None => {
                        st.held_by.insert(sid, HeldTags::One(fg.tag));
                    }
                }
            }
            for sid in touched_sessions {
                *fp.held_shards.entry(sid).or_insert(0) |= bit;
            }
        }
    }

    /// Try acquiring a transaction-scoped weak `Relation` lock on the per-session fast path.
    /// Returns `Some(res)` if handled completely on the fast path, `None` if a strong lock is
    /// active/pending on this relation hash bucket.
    fn try_acquire_fast_path(
        &self,
        sid: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) -> Option<AcquireResult> {
        let bucket = strong_rel_bucket(tag)?;
        if self.strong_rel_refs[bucket].0.load(Ordering::Acquire) != 0 {
            return None;
        }
        let mut fp = self.lock_fp(fp_bucket_of(sid));
        let list = fp.grants.entry(sid).or_default();
        let (pos, newly) = if let Some(idx) = list
            .iter()
            .position(|g| g.tag == *tag && g.scope == scope && g.mode == mode)
        {
            list[idx].count = list[idx].count.saturating_add(1);
            (idx, false)
        } else {
            let idx = list.len();
            list.push(FastGrant {
                tag: tag.clone(),
                scope,
                mode,
                count: 1,
                granted_unix_ms: unix_ms(),
            });
            (idx, true)
        };
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.strong_rel_refs[bucket].0.load(Ordering::SeqCst) == 0 {
            return Some(AcquireResult::Acquired { newly });
        }
        // A strong locker arrived concurrently: undo and fall back to the heavyweight shard.
        if newly {
            list.swap_remove(pos);
        } else {
            list[pos].count -= 1;
        }
        None
    }

    /// Acquire `mode` on `tag` for `session` with `scope`.
    pub fn acquire(
        &self,
        session: &SessionShared,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
        policy: WaitPolicy,
        limits: &WaitLimits,
    ) -> Result<AcquireResult> {
        check_mode(tag, mode)?;
        let sid = session.id;

        // Layer 1: uncontended per-session fast path for weak `Relation` locks.
        if is_weak_rel_lock(tag, scope, mode)
            && let Some(res) = self.try_acquire_fast_path(sid, scope, tag, mode)
        {
            return Ok(res);
        }

        let s = shard_of(tag);
        let is_strong = is_strong_rel_lock(tag, mode);

        // Layer 2: single-shard fast path (no `aux` lock for non-conflicting acquires).
        {
            let mut st = self.lock_shard(s);
            let mut strong_guard = StrongRefGuard::acquire(self, tag, mode);
            if is_strong {
                self.transfer_fp_to_shard(s, &mut st, tag);
            }
            if let Some(entry) = st.entries.get_mut(tag)
                && let Some(g) = entry
                    .granted
                    .iter_mut()
                    .find(|g| g.session == sid && g.scope == scope && g.mode == mode)
            {
                g.count = g.count.saturating_add(1);
                return Ok(AcquireResult::Acquired { newly: false });
            }
            let joined = match st.entries.get(tag) {
                Some(e) => join(e, sid, mode)?,
                None => Join::Grant,
            };
            match joined {
                Join::Grant => {
                    let newly = self.add_grant_in(s, &mut st, tag, sid, scope, mode);
                    if newly {
                        strong_guard.commit();
                    }
                    return Ok(AcquireResult::Acquired { newly });
                }
                Join::Wait(_) if policy != WaitPolicy::Block => {
                    return Ok(AcquireResult::NotAvailable);
                }
                _ => {
                    // Drop `st` before acquiring `aux` to respect `aux -> shards[s]`.
                }
            }
        }

        // Layer 3: slow path (must wait, check immediate deadlock, or re-evaluate under `aux`).
        let slot;
        let event;
        {
            let mut aux = self.lock_aux();
            let mut st = self.lock_shard(s);
            let mut strong_guard = StrongRefGuard::acquire(self, tag, mode);
            if is_strong {
                self.transfer_fp_to_shard(s, &mut st, tag);
            }
            if let Some(entry) = st.entries.get_mut(tag)
                && let Some(g) = entry
                    .granted
                    .iter_mut()
                    .find(|g| g.session == sid && g.scope == scope && g.mode == mode)
            {
                g.count = g.count.saturating_add(1);
                return Ok(AcquireResult::Acquired { newly: false });
            }
            let joined = match st.entries.get(tag) {
                Some(e) => join(e, sid, mode)?,
                None => Join::Grant,
            };
            let place = match joined {
                Join::Grant => {
                    let newly = self.add_grant_in(s, &mut st, tag, sid, scope, mode);
                    if newly {
                        strong_guard.commit();
                    }
                    return Ok(AcquireResult::Acquired { newly });
                }
                _ if policy != WaitPolicy::Block => return Ok(AcquireResult::NotAvailable),
                Join::Deadlock(i) => {
                    let other = st.entries.get(tag).and_then(|e| e.waiters.get(i));
                    let other = other.ok_or_else(|| {
                        error::internal("the waiter of a deadlock is gone".to_string())
                    })?;
                    return Err(simple_deadlock(&aux.serving, tag, sid, scope, mode, other)?);
                }
                Join::Wait(place) => place,
            };
            event = tag.wait_event()?;
            slot = WaitSlot::new();
            let waiter = Waiter {
                session: sid,
                scope,
                mode,
                slot: Arc::clone(&slot),
                since: Instant::now(),
                since_unix_ms: unix_ms(),
            };
            let entry = st.entries.entry(tag.clone()).or_default();
            entry.waiters.insert(place, waiter);
            strong_guard.commit();
            aux.waiting_on.insert(sid, (tag.clone(), Arc::clone(&slot)));
            if let LockScope::Transaction { txn, .. } = scope {
                aux.session_txn.insert(sid, txn);
                self.update_aux_active(&aux);
            }
        }
        session.update_activity(|a| a.wait = Some(WaitEvent { event_type: "Lock", event }));
        let res = self.wait_for_grant(session, scope, tag, mode, limits, &slot);
        session.update_activity(|a| a.wait = None);
        res
    }

    fn wait_for_grant(
        &self,
        session: &SessionShared,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
        limits: &WaitLimits,
        slot: &Arc<WaitSlot>,
    ) -> Result<AcquireResult> {
        let sid = session.id;
        let start = Instant::now();
        let mut deadlock_at = start + Duration::from_millis(limits.deadlock_timeout_ms);
        let lock_deadline = (limits.lock_timeout_ms > 0)
            .then(|| start + Duration::from_millis(limits.lock_timeout_ms));
        let mut deadlock_checked = false;
        pgarbor_common::block_hook::about_to_block();
        loop {
            let guard = lock_slot(slot);
            // Granted is observed BEFORE any timeout / interrupt evaluation.
            let step = if *guard == WaitStatus::Granted {
                Step::Granted
            } else if let Err(e) = session.interrupts.check() {
                Step::Fail(e)
            } else {
                let now = Instant::now();
                if lock_deadline.is_some_and(|d| now >= d) {
                    Step::Fail(error::lock_timeout())
                } else if limits.statement_deadline.is_some_and(|d| now >= d) {
                    Step::Fail(error::statement_timeout())
                } else if !deadlock_checked && now >= deadlock_at {
                    Step::Deadlock
                } else {
                    let mut wait = POLL;
                    let mut bound = |d: Option<Instant>| {
                        if let Some(d) = d {
                            wait = wait.min(d.saturating_duration_since(now));
                        }
                    };
                    if !deadlock_checked {
                        bound(Some(deadlock_at));
                    }
                    bound(lock_deadline);
                    bound(limits.statement_deadline);
                    bound(session.interrupts.deadline());
                    Step::Sleep(wait.max(Duration::from_millis(1)))
                }
            };
            match step {
                Step::Granted => {
                    drop(guard);
                    self.clear_woken(vec![(sid, Arc::clone(slot))]);
                    return Ok(AcquireResult::Acquired { newly: true });
                }
                Step::Fail(e) => {
                    drop(guard);
                    let _ = self.cancel_wait(sid, scope, tag, mode, slot);
                    return Err(e);
                }
                Step::Deadlock => {
                    drop(guard);
                    if self.cancel_yielding(sid) {
                        deadlock_at =
                            Instant::now() + Duration::from_millis(limits.deadlock_timeout_ms);
                        continue;
                    }
                    deadlock_checked = true;
                    match self.deadlock_check(sid, tag, slot) {
                        Ok(DeadlockOutcome::Clear) => {}
                        Ok(DeadlockOutcome::Granted) => {
                            self.clear_woken(vec![(sid, Arc::clone(slot))]);
                            return Ok(AcquireResult::Acquired { newly: true });
                        }
                        Ok(DeadlockOutcome::Victim(e)) => return Err(e),
                        Err(e) => {
                            let _ = self.cancel_wait(sid, scope, tag, mode, slot);
                            return Err(e);
                        }
                    }
                }
                Step::Sleep(d) => {
                    let (g, _) = slot.cv.wait_timeout(guard, d).unwrap_or_else(|e| e.into_inner());
                    drop(g);
                }
            }
        }
    }

    fn deadlock_check(
        &self,
        sid: SessionId,
        tag: &LockTag,
        slot: &Arc<WaitSlot>,
    ) -> Result<DeadlockOutcome> {
        let mut aux = self.lock_aux();
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        if *lock_slot(slot) == WaitStatus::Granted {
            return Ok(DeadlockOutcome::Granted);
        }
        // Build a consistent snapshot of heavyweight entries for `deadlock::check`.
        // Weak fast-path locks cannot participate in any cycle: any conflicting strong request
        // already transferred them into `shards[s]`.
        let mut tmp = LockTable {
            serving: aux.serving.clone(),
            session_txn: aux.session_txn.clone(),
            ..LockTable::default()
        };
        for guard in &shard_guards {
            for (t, entry) in &guard.entries {
                if !entry.is_empty() {
                    tmp.entries.insert(t.clone(), entry.clone());
                }
            }
        }
        match deadlock::check(&tmp, sid)? {
            Verdict::Clear => Ok(DeadlockOutcome::Clear),
            Verdict::Rearrange(orders) => {
                let mut woken = Vec::new();
                for (t, order) in &orders {
                    let s = shard_of(t);
                    if let Some(e) = shard_guards[s].entries.get_mut(t) {
                        e.waiters = order.iter().filter_map(|i| e.waiters.get(*i).cloned()).collect();
                    }
                }
                for t in orders.keys() {
                    let s = shard_of(t);
                    self.grant_waiters_in(s, &mut shard_guards[s], t, &mut woken)?;
                }
                self.clear_woken_aux(&mut aux, woken);
                Ok(DeadlockOutcome::Clear)
            }
            Verdict::Deadlock(cycle) => {
                let err = deadlock::deadlock_error(&cycle)?;
                self.clear_woken_aux(&mut aux, vec![(sid, Arc::clone(slot))]);
                let s = shard_of(tag);
                let mut woken = Vec::new();
                self.remove_waiter_in(&mut shard_guards[s], tag, slot);
                let _ = self.grant_waiters_in(s, &mut shard_guards[s], tag, &mut woken);
                self.clear_woken_aux(&mut aux, woken);
                Ok(DeadlockOutcome::Victim(err))
            }
        }
    }

    fn cancel_wait(
        &self,
        sid: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
        slot: &Arc<WaitSlot>,
    ) -> Result<()> {
        let s = shard_of(tag);
        let mut aux = self.lock_aux();
        let mut st = self.lock_shard(s);
        self.clear_woken_aux(&mut aux, vec![(sid, Arc::clone(slot))]);
        let granted = *lock_slot(slot) == WaitStatus::Granted;
        if granted {
            self.release_one_in(s, &mut st, sid, scope, tag, mode);
        } else {
            self.remove_waiter_in(&mut st, tag, slot);
        }
        let mut woken = Vec::new();
        let res = self.grant_waiters_in(s, &mut st, tag, &mut woken);
        self.clear_woken_aux(&mut aux, woken);
        res
    }

    /// Release ONE count of (session, scope, mode) on `tag` (advisory unlock).
    pub fn release_one(
        &self,
        session: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) -> Result<bool> {
        let s = shard_of(tag);
        let mut st = self.lock_shard(s);
        if is_weak_rel_lock(tag, scope, mode) {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session)
                && let Some(pos) = list
                    .iter()
                    .position(|g| g.tag == *tag && g.scope == scope && g.mode == mode)
            {
                if list[pos].count > 1 {
                    list[pos].count -= 1;
                } else {
                    list.swap_remove(pos);
                    if list.is_empty() {
                        fp.grants.remove(&session);
                    }
                }
                return Ok(true);
            }
        }
        if !self.release_one_in(s, &mut st, session, scope, tag, mode) {
            return Ok(false);
        }
        let mut woken = Vec::new();
        let res = self.grant_waiters_in(s, &mut st, tag, &mut woken);
        drop(st);
        self.clear_woken(woken);
        res?;
        Ok(true)
    }

    /// The transactions of other sessions that hold a conflicting lock on `tag`.
    pub fn conflicting_transactions(
        &self,
        session: SessionId,
        tag: &LockTag,
        mode: LockMode,
    ) -> Result<Vec<(SessionId, TxnId)>> {
        check_mode(tag, mode)?;
        let s = shard_of(tag);
        let st = self.lock_shard(s);
        let mut out = Vec::new();
        for g in st.entries.get(tag).map(|e| e.granted.as_slice()).unwrap_or_default() {
            let LockScope::Transaction { txn, .. } = g.scope else {
                continue;
            };
            if g.session != session && mode.conflicts_with(g.mode)? && !out.contains(&(g.session, txn))
            {
                out.push((g.session, txn));
            }
        }
        // Weak `Relation` locks live in `fp[0..64]` only when no strong lock holds them.
        if is_strong_rel_lock(tag, mode) {
            for b in 0..FP_BUCKETS {
                let fp = self.lock_fp(b);
                for (&sid, list) in &fp.grants {
                    if sid == session {
                        continue;
                    }
                    for g in list {
                        if g.tag != *tag {
                            continue;
                        }
                        let LockScope::Transaction { txn, .. } = g.scope else {
                            continue;
                        };
                        if mode.conflicts_with(g.mode)? && !out.contains(&(sid, txn)) {
                            out.push((sid, txn));
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Wait until transaction `txn` of `holder` has ended (PG `VirtualXactLock`).
    pub fn wait_for_transaction(
        &self,
        session: &SessionShared,
        scope: LockScope,
        holder: &SessionShared,
        txn: TxnId,
        limits: &WaitLimits,
    ) -> Result<()> {
        let tag = LockTag::VirtualTransaction {
            branch: holder.branch,
            database: holder.database_oid,
            session: holder.id,
            txn,
        };
        let s = shard_of(&tag);
        {
            let mut st = self.lock_shard(s);
            if holder.running_transaction() != Some(txn) {
                return Ok(());
            }
            let held = st
                .entries
                .get(&tag)
                .is_some_and(|e| e.granted.iter().any(|g| g.session == holder.id));
            if !held {
                let own = LockScope::Transaction { txn, subxact: SubXactId::TOP };
                self.add_grant_in(s, &mut st, &tag, holder.id, own, LockMode::Exclusive);
                // Re-check after `add_grant_in` (which calls `mark_held_shard`) while still holding
                // `shards[s]`: if the holder ended concurrently, `release_txn` may already have
                // scanned `held_shards` without seeing `s`. Release our synthesized grant so the
                // waiter cannot hang forever and the grant cannot leak.
                if holder.running_transaction() != Some(txn) {
                    self.release_one_in(s, &mut st, holder.id, own, &tag, LockMode::Exclusive);
                    return Ok(());
                }
            }
        }
        self.acquire(session, scope, &tag, LockMode::Share, WaitPolicy::Block, limits)?;
        self.release_one(session.id, scope, &tag, LockMode::Share)?;
        Ok(())
    }

    /// The transaction-scope locks of `txn` as `(tag, mode, subtransaction)`.
    pub(crate) fn transaction_locks(
        &self,
        session: SessionId,
        txn: TxnId,
    ) -> Vec<(LockTag, LockMode, SubXactId)> {
        let shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        let mut out = Vec::new();
        for st in &shard_guards {
            let tags = st.held_by.get(&session).into_iter().flat_map(|h| h.iter());
            for tag in tags.filter(|t| !matches!(t, LockTag::VirtualTransaction { .. })) {
                for g in st.entries.get(tag).into_iter().flat_map(|e| &e.granted) {
                    if let LockScope::Transaction { txn: x, subxact } = g.scope
                        && g.session == session
                        && x == txn
                    {
                        out.push((tag.clone(), g.mode, subxact));
                    }
                }
            }
        }
        let fp = self.lock_fp(fp_bucket_of(session));
        if let Some(list) = fp.grants.get(&session) {
            for g in list {
                if let LockScope::Transaction { txn: x, subxact } = g.scope
                    && x == txn
                {
                    out.push((g.tag.clone(), g.mode, subxact));
                }
            }
        }
        out
    }

    /// Whether `session` holds `tag` for itself as well as for a transaction.
    pub(crate) fn holds_for_session(&self, session: SessionId, tag: &LockTag) -> bool {
        let st = self.lock_shard(shard_of(tag));
        st.entries
            .get(tag)
            .into_iter()
            .flat_map(|e| &e.granted)
            .any(|g| g.session == session && g.scope == LockScope::Session)
    }

    /// Give `session` the locks of a prepared transaction, moving them from `from` if it holds them.
    pub(crate) fn adopt_locks(
        &self,
        from: Option<SessionId>,
        session: SessionId,
        txn: TxnId,
        locks: &[(LockTag, LockMode, SubXactId)],
    ) -> Result<()> {
        let mut aux = self.lock_aux();
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        for (tag, mode, subxact) in locks {
            let s = shard_of(tag);
            let mut strong_guard = StrongRefGuard::acquire(self, tag, *mode);
            if is_strong_rel_lock(tag, *mode) {
                self.transfer_fp_to_shard(s, &mut shard_guards[s], tag);
            }
            if self.add_grant_in(
                s,
                &mut shard_guards[s],
                tag,
                session,
                LockScope::Transaction { txn, subxact: *subxact },
                *mode,
            ) {
                strong_guard.commit();
            }
        }
        aux.session_txn.insert(session, txn);
        if let Some(from) = from {
            let mut woken = Vec::new();
            for (s, shard_guard) in shard_guards.iter_mut().enumerate() {
                self.release_matching_in(
                    s,
                    shard_guard,
                    from,
                    &|_, g| matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn),
                    &mut woken,
                )?;
            }
            {
                let mut fp = self.lock_fp(fp_bucket_of(from));
                if let Some(list) = fp.grants.get_mut(&from) {
                    list.retain(|g| !matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn));
                    if list.is_empty() {
                        fp.grants.remove(&from);
                    }
                }
            }
            if aux.session_txn.get(&from) == Some(&txn) {
                aux.session_txn.remove(&from);
            }
            self.clear_woken_aux(&mut aux, woken);
        }
        self.update_aux_active(&aux);
        Ok(())
    }

    /// Release every Transaction-scope grant of `txn` (commit/abort).
    pub fn release_txn(&self, session: SessionId, txn: TxnId) -> Result<()> {
        let mask = {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session) {
                list.retain(|g| !matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn));
                // Keep a small empty Vec alive for this active session to avoid malloc/free churn
                // on every autocommit statement; `release_session` drops it on disconnect.
                if list.is_empty() && list.capacity() > 16 {
                    fp.grants.remove(&session);
                }
            }
            fp.held_shards.get(&session).copied().unwrap_or(0)
        };
        // Remove grants across all held shards (ascending) before waking any waiter.
        let (mut guards, mut touched, mut bits) = (Vec::new(), Vec::new(), mask);
        while bits != 0 {
            let s = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let mut st = self.lock_shard(s);
            let (_, tags) = self.remove_matching_in(s, &mut st, session, &|_, g| matches!(g.scope, LockScope::Transaction { txn: x, .. } if x == txn));
            if !tags.is_empty() { touched.push((guards.len(), s, tags)); }
            guards.push(st);
        }
        let (mut woken, mut first_err) = (Vec::new(), None);
        for (gi, s, tags) in touched {
            for tag in &tags {
                if let Err(e) = self.grant_waiters_in(s, &mut guards[gi], tag, &mut woken) { first_err.get_or_insert(e); }
            }
        }
        drop(guards);
        if !woken.is_empty() || self.aux_active.load(Ordering::Acquire) != 0 {
            let mut aux = self.lock_aux();
            if aux.session_txn.get(&session) == Some(&txn) {
                aux.session_txn.remove(&session);
            }
            if let Some(balance) = aux.advisory.get_mut(&session) {
                balance.levels_ended(txn, SubXactId::TOP, None);
            }
            self.clear_woken_aux(&mut aux, woken);
            self.update_aux_active(&aux);
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// ROLLBACK TO SAVEPOINT: release Transaction-scope grants of `txn` whose `subxact >= from`.
    pub fn release_subxacts(&self, session: SessionId, txn: TxnId, from: SubXactId) -> Result<()> {
        let mut aux = self.lock_aux();
        if let Some(balance) = aux.advisory.get_mut(&session) {
            balance.levels_ended(txn, from, None);
        }
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        let mut woken = Vec::new();
        let mut first_err = None;
        for (s, st) in shard_guards.iter_mut().enumerate() {
            if let Err(e) = self.release_matching_in(
                s,
                st,
                session,
                &|_, g| {
                    matches!(g.scope, LockScope::Transaction { txn: x, subxact } if x == txn && subxact >= from)
                },
                &mut woken,
            ) {
                first_err.get_or_insert(e);
            }
        }
        {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session) {
                list.retain(|g| {
                    !matches!(g.scope, LockScope::Transaction { txn: x, subxact } if x == txn && subxact >= from)
                });
                if list.is_empty() {
                    fp.grants.remove(&session);
                }
            }
        }
        self.clear_woken_aux(&mut aux, woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// RELEASE SAVEPOINT: re-tag grants of `txn` with `subxact >= from` as `into`.
    pub fn reassign_subxacts(
        &self,
        session: SessionId,
        txn: TxnId,
        from: SubXactId,
        into: SubXactId,
    ) -> Result<()> {
        let mut aux = self.lock_aux();
        if let Some(balance) = aux.advisory.get_mut(&session) {
            balance.levels_ended(txn, from, Some(into));
        }
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        for st in &mut shard_guards {
            let tags: Vec<LockTag> = st
                .held_by
                .get(&session)
                .map(|held| held.iter().cloned().collect())
                .unwrap_or_default();
            for tag in &tags {
                let Some(e) = st.entries.get_mut(tag) else {
                    continue;
                };
                let mut changed = false;
                for g in e.granted.iter_mut() {
                    if g.session != session {
                        continue;
                    }
                    if let LockScope::Transaction { txn: x, subxact } = g.scope
                        && x == txn
                        && subxact >= from
                        && subxact != into
                    {
                        g.scope = LockScope::Transaction { txn, subxact: into };
                        changed = true;
                    }
                }
                if !changed {
                    continue;
                }
                let old = std::mem::take(&mut e.granted);
                let mut merged: Vec<Grant> = Vec::with_capacity(old.len());
                for g in old {
                    if let Some(m) = merged
                        .iter_mut()
                        .find(|m| m.session == g.session && m.scope == g.scope && m.mode == g.mode)
                    {
                        m.count = m.count.saturating_add(g.count);
                        m.granted_unix_ms = m.granted_unix_ms.min(g.granted_unix_ms);
                        // Merged away one duplicate Grant holding a strong refcount slot.
                        self.dec_strong_rel(tag, g.mode);
                    } else {
                        merged.push(g);
                    }
                }
                e.granted = merged;
            }
        }
        {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            if let Some(list) = fp.grants.get_mut(&session) {
                let mut changed = false;
                for g in list.iter_mut() {
                    if let LockScope::Transaction { txn: x, subxact } = g.scope
                        && x == txn
                        && subxact >= from
                        && subxact != into
                    {
                        g.scope = LockScope::Transaction { txn, subxact: into };
                        changed = true;
                    }
                }
                if changed {
                    let old = std::mem::take(list);
                    let mut merged: Vec<FastGrant> = Vec::with_capacity(old.len());
                    for g in old {
                        if let Some(m) = merged
                            .iter_mut()
                            .find(|m| m.tag == g.tag && m.scope == g.scope && m.mode == g.mode)
                        {
                            m.count = m.count.saturating_add(g.count);
                            m.granted_unix_ms = m.granted_unix_ms.min(g.granted_unix_ms);
                        } else {
                            merged.push(g);
                        }
                    }
                    *list = merged;
                }
            }
        }
        Ok(())
    }

    /// Release every Session-scope grant of `session` and remove any queued waiter.
    pub fn release_session(&self, session: SessionId) -> Result<usize> {
        {
            let mut fp = self.lock_fp(fp_bucket_of(session));
            fp.grants.remove(&session);
        }
        let mut aux = self.lock_aux();
        aux.advisory.remove(&session);
        self.update_aux_active(&aux);
        let dequeued = aux.waiting_on.remove(&session).map(|(tag, _)| tag);
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        if let Some(ref tag) = dequeued {
            let s = shard_of(tag);
            if let Some(e) = shard_guards[s].entries.get_mut(tag) {
                let mut i = 0;
                while i < e.waiters.len() {
                    if e.waiters[i].session == session {
                        if let Some(w) = e.waiters.remove(i) {
                            self.dec_strong_rel(tag, w.mode);
                            w.slot.cv.notify_all();
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        }
        let mut total = 0usize;
        let mut woken = Vec::new();
        let mut first_err = None;
        for (s, st) in shard_guards.iter_mut().enumerate() {
            match self.release_matching_in(
                s,
                st,
                session,
                &|_, g| g.scope == LockScope::Session,
                &mut woken,
            ) {
                Ok(n) => total += n,
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Some(ref tag) = dequeued {
            let s = shard_of(tag);
            if let Err(e) = self.grant_waiters_in(s, &mut shard_guards[s], tag, &mut woken) {
                first_err.get_or_insert(e);
            }
        }
        self.clear_woken_aux(&mut aux, woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(total),
        }
    }

    pub fn advisory_spare(&self, session: SessionId, tag: &LockTag, mode: LockMode) -> bool {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return false;
        }
        let mut aux = self.lock_aux();
        let Some(balance) = aux.advisory.get_mut(&session) else {
            return false;
        };
        let key = (tag.clone(), mode, LockScope::Session);
        let spare = balance.get(&key) > 0;
        if spare {
            balance.add(key, -1);
        }
        spare
    }

    pub fn advisory_locked(
        &self,
        session: SessionId,
        scope: LockScope,
        tag: &LockTag,
        mode: LockMode,
    ) {
        let mut aux = self.lock_aux();
        aux.advisory
            .entry(session)
            .or_default()
            .calls
            .push(((tag.clone(), mode, scope), 1));
        self.update_aux_active(&aux);
    }

    pub fn advisory_release(
        &self,
        session: SessionId,
        tag: &LockTag,
        mode: LockMode,
        note: bool,
    ) -> Result<bool> {
        let s = shard_of(tag);
        let mut aux = self.lock_aux();
        let mut st = self.lock_shard(s);
        let key = (tag.clone(), mode, LockScope::Session);
        let balance = aux.advisory.get(&session).map_or(0, |b| b.get(&key));
        if balance < 0 {
            aux.advisory.entry(session).or_default().add(key.clone(), 1);
            self.update_aux_active(&aux);
        } else {
            if balance > 0
                && i64::from(Self::held_count_in(&st, session, tag, mode, LockScope::Session))
                    <= balance
            {
                return Ok(false);
            }
            if !self.release_one_in(s, &mut st, session, LockScope::Session, tag, mode) {
                return Ok(false);
            }
            let mut woken = Vec::new();
            let res = self.grant_waiters_in(s, &mut st, tag, &mut woken);
            self.clear_woken_aux(&mut aux, woken);
            res?;
        }
        if note {
            aux.advisory.entry(session).or_default().calls.push((key, -1));
            self.update_aux_active(&aux);
        }
        Ok(true)
    }

    pub fn advisory_release_all(&self, session: SessionId, note: bool) -> Result<()> {
        let mut aux = self.lock_aux();
        let mut shard_guards: Vec<MutexGuard<'_, ShardTable>> =
            (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
        let is_advisory = |tag: &LockTag| matches!(tag, LockTag::Advisory { .. });
        if note {
            let mut keys: BTreeSet<(LockTag, LockMode)> = BTreeSet::new();
            for st in &shard_guards {
                for tag in st
                    .held_by
                    .get(&session)
                    .into_iter()
                    .flat_map(|h| h.iter())
                    .filter(|t| is_advisory(t))
                {
                    let grants = st.entries.get(tag).into_iter().flat_map(|e| &e.granted);
                    keys.extend(
                        grants
                            .filter(|g| g.session == session && g.scope == LockScope::Session)
                            .map(|g| (tag.clone(), g.mode)),
                    );
                }
            }
            let owed = aux.advisory.get(&session).into_iter().flat_map(|b| b.keys.keys());
            keys.extend(
                owed.filter(|k| k.2 == LockScope::Session)
                    .map(|k| (k.0.clone(), k.1)),
            );
            let mut calls = Vec::new();
            for (tag, mode) in keys {
                let s = shard_of(&tag);
                let held = i64::from(Self::held_count_in(
                    &shard_guards[s],
                    session,
                    &tag,
                    mode,
                    LockScope::Session,
                ));
                let key = (tag, mode, LockScope::Session);
                let virtual_count = held - aux.advisory.get(&session).map_or(0, |b| b.get(&key));
                calls.push((key, -virtual_count));
            }
            aux.advisory.entry(session).or_default().calls.extend(calls);
            self.update_aux_active(&aux);
        }
        if let Some(balance) = aux.advisory.get_mut(&session) {
            balance.keys.retain(|k, _| k.2 != LockScope::Session);
        }
        let mut woken = Vec::new();
        let mut first_err = None;
        for (s, st) in shard_guards.iter_mut().enumerate() {
            if let Err(e) = self.release_matching_in(
                s,
                st,
                session,
                &|tag, g| g.scope == LockScope::Session && is_advisory(tag),
                &mut woken,
            ) {
                first_err.get_or_insert(e);
            }
        }
        self.clear_woken_aux(&mut aux, woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn advisory_mark(&self, session: SessionId) -> usize {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return 0;
        }
        self.lock_aux().advisory.get(&session).map_or(0, |b| b.calls.len())
    }

    pub fn advisory_rewind(&self, session: SessionId, mark: usize) {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(balance) = self.lock_aux().advisory.get_mut(&session) {
            balance.rewind(mark);
        }
    }

    pub fn advisory_settle(&self, session: &SessionShared, limits: &WaitLimits) -> Result<()> {
        if self.advisory_active.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let (owed, policy) = {
            let mut aux = self.lock_aux();
            let Some(balance) = aux.advisory.get_mut(&session.id) else {
                return Ok(());
            };
            let policy = if balance.gave_up { WaitPolicy::Block } else { WaitPolicy::NoWait };
            balance.gave_up = false;
            balance.calls.clear();
            let mut owed = Vec::new();
            let mut spare = Vec::new();
            balance.keys.retain(|key, n| {
                if *n < 0 {
                    owed.push((key.clone(), n.unsigned_abs()));
                } else {
                    spare.push((key.clone(), *n));
                }
                *n < 0
            });
            if owed.is_empty() {
                aux.advisory.remove(&session.id);
                self.update_aux_active(&aux);
            }
            let mut woken = Vec::new();
            for ((tag, mode, scope), n) in spare {
                let s = shard_of(&tag);
                let mut st = self.lock_shard(s);
                for _ in 0..n {
                    self.release_one_in(s, &mut st, session.id, scope, &tag, mode);
                }
                self.grant_waiters_in(s, &mut st, &tag, &mut woken)?;
            }
            self.clear_woken_aux(&mut aux, woken);
            (owed, policy)
        };
        for (key, n) in owed {
            let (tag, mode, scope) = &key;
            for _ in 0..n {
                let got = self.acquire(session, *scope, tag, *mode, policy, limits)?;
                if !matches!(got, AcquireResult::Acquired { .. }) {
                    break;
                }
                let mut aux = self.lock_aux();
                aux.advisory.entry(session.id).or_default().add(key.clone(), 1);
                self.update_aux_active(&aux);
            }
        }
        Ok(())
    }

    pub fn release_session_where(
        &self,
        session: SessionId,
        filter: &dyn Fn(&LockTag) -> bool,
    ) -> Result<usize> {
        let mut total = 0usize;
        let mut woken = Vec::new();
        let mut first_err = None;
        for s in 0..LOCK_SHARDS {
            let mut st = self.lock_shard(s);
            match self.release_matching_in(
                s,
                &mut st,
                session,
                &|tag, g| g.scope == LockScope::Session && filter(tag),
                &mut woken,
            ) {
                Ok(n) => total += n,
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        self.clear_woken(woken);
        match first_err {
            Some(e) => Err(e),
            None => Ok(total),
        }
    }

    pub fn serve(&self, reader: SessionId, caller: SessionId) {
        self.lock_aux().serving.insert(reader, caller);
    }

    pub fn end_serving(&self, reader: SessionId) {
        self.lock_aux().serving.remove(&reader);
    }

    pub fn wake(&self, session: SessionId) -> Result<()> {
        let slot = self.lock_aux().waiting_on.get(&session).map(|(_, s)| Arc::clone(s));
        if let Some(slot) = slot {
            drop(lock_slot(&slot));
            slot.cv.notify_all();
        }
        Ok(())
    }

    pub fn holds(&self, session: SessionId, tag: &LockTag, mode: LockMode) -> Result<bool> {
        let st = self.lock_shard(shard_of(tag));
        if st
            .entries
            .get(tag)
            .is_some_and(|e| e.granted.iter().any(|g| g.session == session && g.mode == mode))
        {
            return Ok(true);
        }
        if matches!(tag, LockTag::Relation { .. }) && is_weak_rel_mode(mode) {
            let fp = self.lock_fp(fp_bucket_of(session));
            if fp
                .grants
                .get(&session)
                .is_some_and(|list| list.iter().any(|g| g.tag == *tag && g.mode == mode))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn has_other_key_locks_with_prefixes(
        &self,
        session: SessionId,
        branch: pgarbor_common::BranchId,
        database: pgarbor_common::Oid,
        prefixes: &[&[u8]],
    ) -> bool {
        if prefixes.is_empty() {
            return false;
        }
        for s in 0..LOCK_SHARDS {
            let st = self.lock_shard(s);
            for (tag, entry) in &st.entries {
                let LockTag::Key { branch: b, database: d, key } = tag else {
                    continue;
                };
                if *b != branch || *d != database {
                    continue;
                }
                if !prefixes.iter().any(|p| key.starts_with(p)) {
                    continue;
                }
                if entry.granted.iter().any(|g| g.session != session)
                    || entry.waiters.iter().any(|w| w.session != session)
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn has_other_key_locks_with_prefix(
        &self,
        session: SessionId,
        branch: pgarbor_common::BranchId,
        database: pgarbor_common::Oid,
        prefix: &[u8],
    ) -> bool {
        self.has_other_key_locks_with_prefixes(session, branch, database, &[prefix])
    }

    pub fn snapshot(&self) -> Result<Vec<LockInfo>> {
        self.snapshot_as(None)
    }

    pub fn snapshot_as(&self, viewer: Option<SessionId>) -> Result<Vec<LockInfo>> {
        let mut rows: Vec<(LockTag, LockInfo)> = Vec::new();
        {
            let aux = self.lock_aux();
            let shard_guards: Vec<MutexGuard<'_, ShardTable>> =
                (0..LOCK_SHARDS).map(|s| self.lock_shard(s)).collect();
            let fp_guards: Vec<MutexGuard<'_, FpState>> =
                (0..FP_BUCKETS).map(|b| self.lock_fp(b)).collect();
            let balance = viewer.and_then(|v| Some((v, aux.advisory.get(&v)?)));
            for ((tag, mode, scope), n) in balance.iter().flat_map(|(_, b)| &b.keys) {
                if let (true, Some(viewer)) = (*n < 0, viewer) {
                    rows.push((
                        tag.clone(),
                        LockInfo {
                            tag: tag_info(tag, tag.locktype()?),
                            session: viewer,
                            mode: *mode,
                            granted: true,
                            scope: *scope,
                            wait_start_unix_ms: None,
                        },
                    ));
                }
            }
            for st in &shard_guards {
                for (tag, e) in &st.entries {
                    let locktype = tag.locktype()?;
                    for g in &e.granted {
                        let spare = balance
                            .filter(|(v, _)| *v == g.session)
                            .map_or(0, |(_, b)| b.get(&(tag.clone(), g.mode, g.scope)));
                        if spare > 0 && i64::from(g.count) <= spare {
                            continue;
                        }
                        rows.push((
                            tag.clone(),
                            LockInfo {
                                tag: tag_info(tag, locktype),
                                session: g.session,
                                mode: g.mode,
                                granted: true,
                                scope: g.scope,
                                wait_start_unix_ms: None,
                            },
                        ));
                    }
                    for w in &e.waiters {
                        rows.push((
                            tag.clone(),
                            LockInfo {
                                tag: tag_info(tag, locktype),
                                session: w.session,
                                mode: w.mode,
                                granted: false,
                                scope: w.scope,
                                wait_start_unix_ms: Some(w.since_unix_ms),
                            },
                        ));
                    }
                }
            }
            for fp in &fp_guards {
                for (&sid, list) in &fp.grants {
                    for g in list {
                        let locktype = g.tag.locktype()?;
                        rows.push((
                            g.tag.clone(),
                            LockInfo {
                                tag: tag_info(&g.tag, locktype),
                                session: sid,
                                mode: g.mode,
                                granted: true,
                                scope: g.scope,
                                wait_start_unix_ms: None,
                            },
                        ));
                    }
                }
            }
        }
        rows.sort_by(|a, b| {
            (a.1.session, std::cmp::Reverse(a.1.granted), a.1.tag.locktype, &a.0, a.1.mode).cmp(&(
                b.1.session,
                std::cmp::Reverse(b.1.granted),
                b.1.tag.locktype,
                &b.0,
                b.1.mode,
            ))
        });
        Ok(rows.into_iter().map(|(_, i)| i).collect())
    }

    pub fn key_waits(&self) -> Result<Vec<KeyWait>> {
        let aux = self.lock_aux();
        let mut waits = Vec::new();
        for (session, (tag, _)) in &aux.waiting_on {
            let LockTag::Key { key, .. } = tag else {
                continue;
            };
            let st = self.lock_shard(shard_of(tag));
            let Some(entry) = st.entries.get(tag) else {
                continue;
            };
            let Some(pos) = entry.waiters.iter().position(|w| w.session == *session) else {
                continue;
            };
            let waiter = &entry.waiters[pos];
            let blocks = |other: SessionId, mode: LockMode| {
                Ok(other != *session && waiter.mode.conflicts_with(mode)?)
            };
            let mut wait = KeyWait {
                session: *session,
                key: key.clone(),
                mode: waiter.mode,
                since_unix_ms: waiter.since_unix_ms,
                holders: Vec::new(),
                ahead: Vec::new(),
            };
            for g in &entry.granted {
                if blocks(g.session, g.mode)? && !wait.holders.contains(&g.session) {
                    wait.holders.push(g.session);
                }
            }
            for w in entry.waiters.iter().take(pos) {
                if blocks(w.session, w.mode)? {
                    wait.ahead.push(w.session);
                }
            }
            waits.push(wait);
        }
        waits.sort_by_key(|w| w.session);
        Ok(waits)
    }

    pub fn blocking_sessions(&self, session: SessionId) -> Result<Vec<SessionId>> {
        let tag = {
            let aux = self.lock_aux();
            aux.waiting_on.get(&session).map(|(t, _)| t.clone())
        };
        let Some(tag) = tag else {
            return Ok(Vec::new());
        };
        let st = self.lock_shard(shard_of(&tag));
        let Some(entry) = st.entries.get(&tag) else {
            return Ok(Vec::new());
        };
        let Some(pos) = entry.waiters.iter().position(|w| w.session == session) else {
            return Ok(Vec::new());
        };
        let mode = entry.waiters[pos].mode;
        let mut out: BTreeSet<SessionId> = BTreeSet::new();
        for g in &entry.granted {
            if g.session != session && mode.conflicts_with(g.mode)? {
                out.insert(g.session);
            }
        }
        for w in entry.waiters.iter().take(pos) {
            if w.session != session && mode.conflicts_with(w.mode)? {
                out.insert(w.session);
            }
        }
        Ok(out.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::BranchId;

    fn tag(n: u32) -> LockTag {
        LockTag::Relation { branch: BranchId([1; 16]), database: 5, relid: n }
    }

    fn key_tag(k: u64) -> LockTag {
        let mut key = 16384u32.to_be_bytes().to_vec();
        key.extend_from_slice(&k.to_be_bytes());
        LockTag::Key { branch: BranchId([1; 16]), database: 5, key }
    }

    fn txn_scope(t: u64, s: u32) -> LockScope {
        LockScope::Transaction { txn: TxnId(t), subxact: SubXactId(s) }
    }

    fn make_session(id: i32) -> Arc<SessionShared> {
        SessionShared::detached(SessionId(id), BranchId([1; 16]), "main", 5)
    }

    #[test]
    fn grant_count_and_release_one() {
        let mgr = LockManager::new();
        let tg = tag(16384);
        let s = shard_of(&tg);
        let mut st = mgr.lock_shard(s);
        assert!(mgr.add_grant_in(s, &mut st, &tg, SessionId(1), LockScope::Session, LockMode::Share));
        assert!(!mgr.add_grant_in(s, &mut st, &tg, SessionId(1), LockScope::Session, LockMode::Share));
        assert!(mgr.release_one_in(s, &mut st, SessionId(1), LockScope::Session, &tg, LockMode::Share));
        assert!(st.held_by.contains_key(&SessionId(1)));
        assert!(mgr.release_one_in(s, &mut st, SessionId(1), LockScope::Session, &tg, LockMode::Share));
        assert!(!st.held_by.contains_key(&SessionId(1)));
        assert!(!mgr.release_one_in(s, &mut st, SessionId(1), LockScope::Session, &tg, LockMode::Share));
    }

    #[test]
    fn release_matching_filters_by_scope() {
        let mgr = LockManager::new();
        let t1 = tag(16384);
        let t2 = tag(16385);
        for (tg, scope) in [(t1.clone(), LockScope::Session), (t2.clone(), txn_scope(7, 0))] {
            let s = shard_of(&tg);
            let mut st = mgr.lock_shard(s);
            mgr.add_grant_in(s, &mut st, &tg, SessionId(1), scope, LockMode::Share);
        }
        let n = mgr.release_session(SessionId(1)).unwrap();
        assert_eq!(n, 1);
        assert!(mgr.holds(SessionId(1), &t2, LockMode::Share).unwrap());
        assert!(!mgr.holds(SessionId(1), &t1, LockMode::Share).unwrap());
    }

    #[test]
    fn grant_waiters_grants_and_wakes() {
        let mgr = LockManager::new();
        let tg = tag(16384);
        let s = shard_of(&tg);
        let slot = WaitSlot::new();
        let mut st = mgr.lock_shard(s);
        st.entries.entry(tg.clone()).or_default().waiters.push_back(Waiter {
            session: SessionId(2),
            scope: LockScope::Session,
            mode: LockMode::Exclusive,
            slot: Arc::clone(&slot),
            since: Instant::now(),
            since_unix_ms: 0,
        });
        let mut woken = Vec::new();
        mgr.grant_waiters_in(s, &mut st, &tg, &mut woken).unwrap();
        assert_eq!(*lock_slot(&slot), WaitStatus::Granted);
        assert_eq!(st.entries[&tg].granted.len(), 1);
        assert_eq!(woken.len(), 1);
    }

    #[test]
    fn fast_path_weak_locks_transfer_on_strong_acquire_and_release_cleanly() {
        let mgr = Arc::new(LockManager::new());
        let rel = tag(16384);
        let bucket = strong_rel_bucket(&rel).unwrap();
        let s1 = make_session(1);
        let s2 = make_session(2);
        let limits = WaitLimits {
            deadlock_timeout_ms: 50,
            lock_timeout_ms: 0,
            statement_deadline: None,
        };

        assert_eq!(
            mgr.acquire(&s1, txn_scope(10, 0), &rel, LockMode::RowExclusive, WaitPolicy::Block, &limits)
                .unwrap(),
            AcquireResult::Acquired { newly: true }
        );
        // Stored on fast path: visible in `holds` and `snapshot`.
        assert!(mgr.holds(SessionId(1), &rel, LockMode::RowExclusive).unwrap());
        assert_eq!(mgr.snapshot().unwrap().len(), 1);
        assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 0);

        // Strong NoWait transfers s1 to heavyweight shard and reports NotAvailable.
        assert_eq!(
            mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::NoWait, &limits)
                .unwrap(),
            AcquireResult::NotAvailable
        );
        assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 0);
        assert!(mgr.holds(SessionId(1), &rel, LockMode::RowExclusive).unwrap());
        assert_eq!(mgr.snapshot().unwrap().len(), 1);
        assert!(
            mgr.lock_shard(shard_of(&rel))
                .entries
                .get(&rel)
                .is_some_and(|e| e.granted.len() == 1)
        );

        mgr.release_txn(SessionId(1), TxnId(10)).unwrap();
        assert!(!mgr.holds(SessionId(1), &rel, LockMode::RowExclusive).unwrap());
        assert!(mgr.snapshot().unwrap().is_empty());

        // Now strong lock succeeds and releases its strong_rel_refs slot cleanly.
        assert_eq!(
            mgr.acquire(&s2, txn_scope(20, 0), &rel, LockMode::AccessExclusive, WaitPolicy::Block, &limits)
                .unwrap(),
            AcquireResult::Acquired { newly: true }
        );
        assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 1);
        mgr.release_txn(SessionId(2), TxnId(20)).unwrap();
        assert_eq!(mgr.strong_rel_refs[bucket].0.load(Ordering::SeqCst), 0);
        assert!(mgr.snapshot().unwrap().is_empty());
    }

    #[test]
    fn concurrent_fast_path_and_disjoint_key_locks_plus_deadlock() {
        let mgr = Arc::new(LockManager::new());
        let rel = tag(16384);
        let limits = WaitLimits {
            deadlock_timeout_ms: 50,
            lock_timeout_ms: 2000,
            statement_deadline: None,
        };
        let handles: Vec<_> = (1..=8i32)
            .map(|tid| {
                let mgr = Arc::clone(&mgr);
                let rel = rel.clone();
                std::thread::spawn(move || {
                    let sess = make_session(tid);
                    for i in 0..200u64 {
                        let txn = (tid as u64) * 1000 + i;
                        let scope = txn_scope(txn, 0);
                        let key = key_tag((tid as u64) * 1000 + i);
                        mgr.acquire(&sess, scope, &rel, LockMode::RowExclusive, WaitPolicy::Block, &limits)
                            .unwrap();
                        mgr.acquire(&sess, scope, &key, LockMode::ForNoKeyUpdate, WaitPolicy::Block, &limits)
                            .unwrap();
                        mgr.release_txn(sess.id, TxnId(txn)).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(mgr.snapshot().unwrap().is_empty());
        assert_eq!(mgr.aux_active.load(Ordering::Acquire), 0);
        assert_eq!(mgr.advisory_active.load(Ordering::Acquire), 0);

        // Two-session cross-shard deadlock returns 40P01.
        let s1 = make_session(10);
        let s2 = make_session(20);
        let k1 = key_tag(1);
        let k2 = key_tag(2);
        mgr.acquire(&s1, txn_scope(100, 0), &k1, LockMode::ForUpdate, WaitPolicy::Block, &limits)
            .unwrap();
        mgr.acquire(&s2, txn_scope(200, 0), &k2, LockMode::ForUpdate, WaitPolicy::Block, &limits)
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (m1, m2) = (Arc::clone(&mgr), Arc::clone(&mgr));
        let (b1, b2) = (Arc::clone(&barrier), Arc::clone(&barrier));
        let (ss1, ss2) = (Arc::clone(&s1), Arc::clone(&s2));
        let (kk1, kk2) = (k1.clone(), k2.clone());
        let t1 = std::thread::spawn(move || {
            b1.wait();
            m1.acquire(&ss1, txn_scope(100, 0), &kk2, LockMode::ForUpdate, WaitPolicy::Block, &limits)
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            m2.acquire(&ss2, txn_scope(200, 0), &kk1, LockMode::ForUpdate, WaitPolicy::Block, &limits)
        });
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        let deadlocked = [&r1, &r2]
            .into_iter()
            .filter(|r| matches!(r, Err(e) if e.sqlstate.code() == "40P01"))
            .count();
        assert_eq!(deadlocked, 1, "r1={r1:?}, r2={r2:?}");
        mgr.release_txn(s1.id, TxnId(100)).unwrap();
        mgr.release_txn(s2.id, TxnId(200)).unwrap();
        assert!(mgr.snapshot().unwrap().is_empty());
    }

    #[test]
    fn has_other_key_locks_with_prefixes_checks_owner_scope_and_prefix() {
        let mgr = LockManager::default();
        let br = BranchId([1; 16]);
        let pfx = 16384u32.to_be_bytes();
        let other_pfx = 16385u32.to_be_bytes();
        let mut key = pfx.to_vec();
        key.extend_from_slice(&42u64.to_be_bytes());
        let tag = LockTag::Key { branch: br, database: 5, key };
        let s = shard_of(&tag);
        let mut st = mgr.lock_shard(s);
        mgr.add_grant_in(s, &mut st, &tag, SessionId(1), txn_scope(10, 0), LockMode::ForUpdate);
        drop(st);

        assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(1), br, 5, &[&pfx]));
        assert!(mgr.has_other_key_locks_with_prefixes(SessionId(2), br, 5, &[&pfx]));
        assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(2), br, 5, &[&other_pfx]));
        assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(2), br, 6, &[&pfx]));
        assert!(!mgr.has_other_key_locks_with_prefixes(SessionId(2), BranchId([2; 16]), 5, &[&pfx]));
    }

    #[test]
    fn wait_for_transaction_race_leaves_no_leaked_grant() {
        let mgr = Arc::new(LockManager::default());
        let br = BranchId([9; 16]);
        let holder = SessionShared::detached(SessionId(1), br, "main", 5);
        let waiter = SessionShared::detached(SessionId(2), br, "main", 5);
        let limits = WaitLimits {
            lock_timeout_ms: 2000,
            ..WaitLimits::default()
        };
        for i in 1..=200u64 {
            let txn = TxnId(i);
            *holder.running() = Some(crate::session::Running { txn, snapshot: None, cursors: Default::default() });
            let m = Arc::clone(&mgr);
            let h = Arc::clone(&holder);
            let t = std::thread::spawn(move || {
                std::thread::yield_now();
                *h.running() = None;
                m.release_txn(h.id, txn).unwrap();
            });
            mgr.wait_for_transaction(&waiter, txn_scope(1000 + i, 0), &holder, txn, &limits).unwrap();
            t.join().unwrap();
            assert!(mgr.snapshot().unwrap().is_empty(), "leaked lock on iteration {i}");
        }
    }
}
