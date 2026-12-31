//! Native (threaded) group commit leader election, follower wait loop, and queue draining.
use super::*;
use pgarbor_common::PgError;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

/// Maximum consecutive deferred batches drained by one leader before handing leadership to a
/// waiting follower (eliminates condvar handoff bubbles while preventing starvation).
const MAX_DEFERRED_LEADER_DRAINS: usize = 32;

#[derive(Debug)]
enum SlotState {
    Queued(Option<CommitRequest>),
    BecomeLeader(Option<CommitRequest>),
    Finished(Option<CommitResult>),
    Aborted(Option<PgError>),
}

#[derive(Debug)]
struct CommitSlot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

impl CommitSlot {
    fn new(req: CommitRequest) -> Arc<CommitSlot> {
        Arc::new(CommitSlot { state: Mutex::new(SlotState::Queued(Some(req))), cv: Condvar::new() })
    }

    fn reset(&self, req: CommitRequest) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = SlotState::Queued(Some(req));
    }

    fn take_request(&self) -> Option<CommitRequest> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *guard {
            SlotState::Queued(req) | SlotState::BecomeLeader(req) => req.take(),
            SlotState::Finished(_) | SlotState::Aborted(_) => None,
        }
    }

    fn promote(&self, req: CommitRequest) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = SlotState::BecomeLeader(Some(req));
        self.cv.notify_one();
    }

    fn finish(&self, res: CommitResult) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = SlotState::Finished(Some(res));
        self.cv.notify_one();
    }
}

thread_local! {
    static THREAD_COMMIT_SLOT: RefCell<Option<Arc<CommitSlot>>> = const { RefCell::new(None) };
}

fn acquire_thread_slot(req: CommitRequest) -> Arc<CommitSlot> {
    THREAD_COMMIT_SLOT.with(|cell| {
        let mut opt = cell.borrow_mut();
        if let Some(slot) = opt.as_ref() {
            slot.reset(req);
            Arc::clone(slot)
        } else {
            let slot = CommitSlot::new(req);
            *opt = Some(Arc::clone(&slot));
            slot
        }
    })
}

#[derive(Debug, Default)]
pub(super) struct QueueState {
    leader_active: bool,
    leader_waiting: bool,
    last_batch_size: usize,
    recent_sync_writers: Vec<(SessionId, Instant)>,
    queue: VecDeque<(Arc<CommitSlot>, bool)>,
}

impl QueueState {
    pub(super) fn record_sync_writer(&mut self, sid: SessionId, now: Instant) {
        self.prune_sync_writers(now);
        if let Some(entry) = self.recent_sync_writers.iter_mut().find(|(id, _)| *id == sid) {
            entry.1 = now;
        } else if self.recent_sync_writers.len() < MAX_BATCH_SIZE {
            self.recent_sync_writers.push((sid, now));
        }
    }

    fn prune_sync_writers(&mut self, now: Instant) {
        self.recent_sync_writers
            .retain(|(_, ts)| now.saturating_duration_since(*ts) <= RECENT_SYNC_WINDOW);
    }

    pub(super) fn sync_target(&mut self, now: Instant) -> usize {
        self.prune_sync_writers(now);
        self.recent_sync_writers.len().max(self.last_batch_size).min(MAX_BATCH_SIZE)
    }
}

struct LeaderGuard<'a> {
    gc: &'a GroupCommit,
    active: bool,
    followers: Vec<Arc<CommitSlot>>,
}

impl<'a> LeaderGuard<'a> {
    fn handoff(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let next = {
            let mut state = self.gc.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((slot, _)) = state.queue.pop_front() {
                // Keep `leader_active = true` across the handoff so no third thread races in
                // as a second leader.
                Some(slot)
            } else {
                state.leader_active = false;
                None
            }
        };
        if let Some(slot) = next
            && let Some(req) = slot.take_request() {
                slot.promote(req);
            }
    }
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        // Only runs on unwind before `handoff()` completes.
        if self.active {
            self.handoff();
        }
        for slot in self.followers.drain(..) {
            let mut guard = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(&*guard, SlotState::Queued(_)) {
                *guard = SlotState::Aborted(Some(PgError::internal("group commit leader aborted")));
                slot.cv.notify_one();
            }
        }
    }
}

/// Process-local group commit coordinator owned by [`Engine`].
#[derive(Debug, Default)]
pub struct GroupCommit {
    state: Mutex<QueueState>,
    cv: Condvar,
    counters: GroupCommitCounters,
}

impl GroupCommit {
    pub fn new() -> GroupCommit {
        GroupCommit::default()
    }

    pub fn stats(&self) -> GroupCommitStats {
        self.counters.snapshot()
    }

    #[cfg(test)]
    pub(super) fn counters(&self) -> &GroupCommitCounters {
        &self.counters
    }

    #[cfg(test)]
    pub(super) fn test_leader_guard_panic_wakes_taken_follower(
        self: &Arc<Self>,
        req_txn: Txn,
    ) -> Result<CommitOutcome> {
        let slot = CommitSlot::new(CommitRequest {
            txn: req_txn,
            seq_relids: Vec::new(),
            only_pending: false,
        });
        // Simulate `drain_queue` having already popped the request (`SlotState::Queued(None)`).
        let _taken = slot.take_request();
        let waiter = Arc::clone(&slot);
        let gc_wait = Arc::clone(self);
        let (tx, rx) = std::sync::mpsc::channel();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = LeaderGuard { gc: self, active: true, followers: vec![slot] };
            std::thread::spawn(move || {
                let _ = tx.send(gc_wait.wait_as_follower(waiter));
            });
            panic!("simulated execute_batch panic");
        }));
        assert!(panic_res.is_err());
        rx.recv_timeout(std::time::Duration::from_secs(2)).expect("follower deadlocked!")
    }

    /// Submit a prepared commit request. Either leads a batch immediately or waits on its
    /// reusable per-thread condvar slot until a leader promotes it or completes its commit.
    ///
    /// Fast path for `synchronous_commit = off`: drains any already-queued writers under the
    /// initial lock acquisition, avoids waking `self.cv` when no leader is waiting, and can
    /// drain consecutive deferred batches directly to eliminate condvar handoff bubbles.
    pub(crate) fn commit(&self, txn: Txn, seq_relids: Vec<RelId>, only_pending: bool) -> Result<CommitOutcome> {
        let defer = !txn.synchronous_commit().requires_sync_on_commit();
        let req = CommitRequest { txn, seq_relids, only_pending };
        let mut batch: Vec<CommitRequest>;
        let mut followers: Vec<Arc<CommitSlot>>;
        let drained_deferred: bool;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.leader_active {
                state.leader_active = true;
                if defer || !req.txn.engine.container().is_syncing() {
                    let qlen = state.queue.len().min(MAX_BATCH_SIZE - 1);
                    batch = Vec::with_capacity(1 + qlen);
                    followers = Vec::with_capacity(qlen);
                    batch.push(req);
                    if qlen > 0 {
                        Self::drain_queue_requests(&mut state, &mut followers, &mut batch);
                    }
                    state.last_batch_size = batch.len();
                    drained_deferred = true;
                } else {
                    let cap = state.last_batch_size.clamp(1, MAX_BATCH_SIZE);
                    batch = Vec::with_capacity(cap);
                    followers = Vec::with_capacity(cap.saturating_sub(1));
                    batch.push(req);
                    drained_deferred = false;
                }
            } else {
                let slot = acquire_thread_slot(req);
                state.queue.push_back((Arc::clone(&slot), defer));
                if state.leader_waiting {
                    self.cv.notify_one();
                }
                drop(state);
                return self.wait_as_follower(slot);
            }
        }
        self.run_as_leader_batch(batch, followers, drained_deferred)
    }

    // PG 18.7 `procarray.c`: `ProcArrayGroupClearXid` follower wait loop.
    fn wait_as_follower(&self, slot: Arc<CommitSlot>) -> Result<CommitOutcome> {
        let mut guard = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &mut *guard {
                SlotState::Queued(_) => {
                    guard = slot.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                SlotState::BecomeLeader(req) => {
                    let req = req.take();
                    drop(guard);
                    let req = match req {
                        Some(req) => req,
                        None => return Err(PgError::internal("promoted group commit slot missing request")),
                    };
                    return self.run_as_leader(req);
                }
                SlotState::Finished(res) => {
                    let res = res.take();
                    drop(guard);
                    let res = match res {
                        Some(res) => res,
                        None => return Err(PgError::internal("finished group commit slot missing result")),
                    };
                    return finalize_member(res);
                }
                SlotState::Aborted(err) => {
                    let err = err
                        .take()
                        .unwrap_or_else(|| PgError::internal("group commit leader aborted"));
                    drop(guard);
                    return Err(err);
                }
            }
        }
    }

    // PG 18.7 `xlog.c`: `XLogFlush` leader collection + `CommitDelay` / `CommitSiblings`
    // heuristic, followed by one durable `WriteTxn` and follower wakeups outside locks.
    fn run_as_leader(&self, first: CommitRequest) -> Result<CommitOutcome> {
        let defer = !first.txn.synchronous_commit().requires_sync_on_commit();
        let engine = Arc::clone(&first.txn.engine);
        let mut batch: Vec<CommitRequest>;
        let mut followers: Vec<Arc<CommitSlot>>;
        let already_drained = if defer || !engine.container().is_syncing() {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let qlen = state.queue.len().min(MAX_BATCH_SIZE - 1);
            batch = Vec::with_capacity(1 + qlen);
            followers = Vec::with_capacity(qlen);
            batch.push(first);
            if qlen > 0 {
                Self::drain_queue_requests(&mut state, &mut followers, &mut batch);
            }
            state.last_batch_size = batch.len();
            true
        } else {
            let cap = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_batch_size
                .clamp(1, MAX_BATCH_SIZE);
            batch = Vec::with_capacity(cap);
            followers = Vec::with_capacity(cap.saturating_sub(1));
            batch.push(first);
            false
        };
        self.run_as_leader_batch(batch, followers, already_drained)
    }

    fn run_as_leader_batch(
        &self,
        mut batch: Vec<CommitRequest>,
        followers: Vec<Arc<CommitSlot>>,
        mut already_drained: bool,
    ) -> Result<CommitOutcome> {
        let engine = Arc::clone(&batch[0].txn.engine);
        let mut guard = LeaderGuard { gc: self, active: true, followers };

        if !already_drained {
            let mut batch_sessions: Vec<SessionId> = Vec::with_capacity(MAX_BATCH_SIZE.min(16));
            for req in &batch {
                batch_sessions.push(req.txn.session.id);
            }
            self.collect_batch(&engine, &mut guard.followers, &mut batch, &mut batch_sessions);
        }
        // Keep followers inside `guard` across `execute_batch` so a panic/unwind wakes every
        // waiting follower slot via `LeaderGuard::drop`.
        let results = execute_batch(&engine, &self.counters, batch);
        let mut prev_followers = std::mem::take(&mut guard.followers);

        // On the deferred / non-syncing fast path, drain up to MAX_DEFERRED_LEADER_DRAINS
        // consecutive deferred batches directly without waking a new leader via condvar,
        // waking the completed batch's followers while executing the next batch.
        let mut drains = 0usize;
        let mut results_iter = results.into_iter();
        let leader_res = results_iter
            .next()
            .ok_or_else(|| PgError::internal("group commit batch missing leader result"))?;
        let mut prev_results: Vec<CommitResult> = results_iter.collect();

        while already_drained && drains < MAX_DEFERRED_LEADER_DRAINS {
            let next_batch = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.queue.is_empty() {
                    state.leader_active = false;
                    guard.active = false;
                    None
                } else if !engine.container().is_syncing()
                    || state.queue.iter().take(MAX_BATCH_SIZE).all(|(_, is_defer)| *is_defer)
                {
                    let qlen = state.queue.len().min(MAX_BATCH_SIZE);
                    let mut nb = Vec::with_capacity(qlen);
                    let mut nf = Vec::with_capacity(qlen);
                    Self::drain_queue_requests(&mut state, &mut nf, &mut nb);
                    state.last_batch_size = nb.len();
                    Some((nb, nf))
                } else {
                    // A syncing committer is waiting: hand leadership off to preserve FIFO order.
                    None
                }
            };
            for (slot, res) in std::mem::take(&mut prev_followers).into_iter().zip(std::mem::take(&mut prev_results)) {
                slot.finish(res);
            }
            let Some((nb, nf)) = next_batch else {
                break;
            };
            if nb.is_empty() {
                continue;
            }
            drains += 1;
            guard.followers = nf;
            let next_results = execute_batch(&engine, &self.counters, nb);
            prev_followers = std::mem::take(&mut guard.followers);
            prev_results = next_results;
            already_drained = true;
        }

        // Hand off leadership before waking any remaining followers so the next batch can begin
        // draining in parallel with this batch's lock release. `SequenceStore.entries` is already
        // updated and released before this point.
        guard.handoff();

        for (slot, res) in prev_followers.into_iter().zip(prev_results) {
            slot.finish(res);
        }
        finalize_member(leader_res)
    }

    // Drain already-queued committers immediately, then adaptively coalesce `SyncMode::Full`
    // batches while other active writer sessions (or recently committing sync=on siblings in
    // their client round-trip) are expected to join. Single-client workloads pay zero wait.
    fn collect_batch(
        &self,
        engine: &Engine,
        followers: &mut Vec<Arc<CommitSlot>>,
        batch: &mut Vec<CommitRequest>,
        batch_sessions: &mut Vec<SessionId>,
    ) {
        let start = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for req in batch.iter() {
            if !req.only_pending && req.txn.synchronous_commit().requires_sync_on_commit() {
                state.record_sync_writer(req.txn.session.id, start);
            }
        }
        Self::drain_queue(&mut state, followers, batch, batch_sessions, start);
        if batch.len() >= MAX_BATCH_SIZE
            || !engine.container().is_syncing()
            || batch.iter().all(|r| !r.txn.synchronous_commit().requires_sync_on_commit())
        {
            state.last_batch_size = batch.len();
            return;
        }
        let tuning = engine.session_commit_tuning(batch[0].txn.session.id);
        let explicit_delay = (tuning.delay_us > 0).then(|| Duration::from_micros(u64::from(tuning.delay_us)));
        let wait_for_siblings = |state: &mut QueueState, batch_len: usize, sessions: &[SessionId], now: Instant| {
            let target = state.sync_target(now);
            if explicit_delay.is_some() {
                let needed = tuning.siblings as usize;
                return minimum_active_backends(engine, sessions, needed);
            }
            if target > 1 {
                return batch_len < target;
            }
            minimum_active_backends(engine, sessions, COMMIT_SIBLINGS)
        };
        if !wait_for_siblings(&mut state, batch.len(), batch_sessions, start) {
            state.last_batch_size = batch.len();
            return;
        }
        let hard_deadline = start + explicit_delay.unwrap_or(COMMIT_DELAY_MAX);
        let mut gap_deadline = start + explicit_delay.unwrap_or(COMMIT_GAP);
        loop {
            let before = batch.len();
            let now = Instant::now();
            Self::drain_queue(&mut state, followers, batch, batch_sessions, now);
            if batch.len() > before && explicit_delay.is_none() {
                gap_deadline = now + COMMIT_GAP;
            }
            if batch.len() >= MAX_BATCH_SIZE
                || !wait_for_siblings(&mut state, batch.len(), batch_sessions, now)
            {
                state.last_batch_size = batch.len();
                return;
            }
            let deadline = gap_deadline.min(hard_deadline);
            if now >= deadline {
                state.last_batch_size = batch.len();
                return;
            }
            let remaining = deadline.saturating_duration_since(now);
            state.leader_waiting = true;
            let (next_state, _) = self.cv.wait_timeout(state, remaining).unwrap_or_else(|e| e.into_inner());
            state = next_state;
            state.leader_waiting = false;
        }
    }

    fn drain_queue(
        state: &mut QueueState,
        followers: &mut Vec<Arc<CommitSlot>>,
        batch: &mut Vec<CommitRequest>,
        batch_sessions: &mut Vec<SessionId>,
        now: Instant,
    ) {
        while batch.len() < MAX_BATCH_SIZE {
            let Some((slot, _)) = state.queue.pop_front() else {
                break;
            };
            if let Some(req) = slot.take_request() {
                if !req.only_pending && req.txn.synchronous_commit().requires_sync_on_commit() {
                    state.record_sync_writer(req.txn.session.id, now);
                }
                batch_sessions.push(req.txn.session.id);
                batch.push(req);
                followers.push(slot);
            }
        }
    }

    fn drain_queue_requests(
        state: &mut QueueState,
        followers: &mut Vec<Arc<CommitSlot>>,
        batch: &mut Vec<CommitRequest>,
    ) {
        while batch.len() < MAX_BATCH_SIZE {
            let Some((slot, _)) = state.queue.pop_front() else {
                break;
            };
            if let Some(req) = slot.take_request() {
                batch.push(req);
                followers.push(slot);
            }
        }
    }
}
