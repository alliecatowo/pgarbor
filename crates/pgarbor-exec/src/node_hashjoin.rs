//! Hash join (lease EXE-17, north-star). PG: `nodeHashjoin.c`, `nodeHash.c`. Layout: plan.rs
//! `HashJoinNode` (INNER child = build side).
//!
//! ## Build
//! On the first `next` (and again after `rescan` if `ex.epoch()` changed since the build, otherwise
//! the table is reused): drain the inner child; for each inner row evaluate `inner_keys` over it; a row
//! with ANY NULL key can never match (`=` semantics) and is not inserted (but it is remembered for
//! `Right`/`Full` unmatched output). Hash table: `HashMap<Vec<u8>, Vec<usize>>` from the key bytes to
//! indexes into `Vec<InnerEntry{row, matched: bool}>`, where the key bytes are
//! `keycodec::encode_key_vec(env, [KeyColumn::asc(ty_i)], key values)` (equal SQL values <=> equal
//! bytes by the keycodec contract, so no separate hash/eq callbacks are needed). `outer_keys[i].ty`
//! and `inner_keys[i].ty` must be identical (the planner inserts casts); if not, XX000
//! `hash join key types differ`.
//!
//! ## Probe, per outer row `o`
//! Evaluate `outer_keys` over `o`. NULL key (any column) -> no match. Candidates = the bucket; for each
//! candidate evaluate the residual `qual` over `o ++ inner` (`eval_opt_qual`); a candidate satisfying it
//! is a match (mark `matched`).
//! * `Inner`: emit `o ++ inner` per match.   * `Left`: matches, else `o ++ NULLs` if none.
//! * `Semi`: emit `o` at the first match.   * `Anti`: emit `o` if there was no match.
//! * `Right`: matches as Inner; after the outer side is exhausted emit `NULLs ++ inner` for every inner
//!   entry (including NULL-key rows) never matched.   * `Full`: Left behavior plus the Right tail.
//! Candidates of a bucket are walked newest first (the order of PG's chains). Multiple matches produce multiple output rows; emit lazily (keep a pending-output queue so `next`
//! returns one row per call). Output row = `outer ++ inner` (Semi/Anti: outer only).
//! `rescan(params)`: rescan the outer child; the build side is reused when the epoch is unchanged,
//! otherwise rebuilt after rescanning the inner child.
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use pgarbor_common::{PgError, Result, FIRST_NORMAL_OID};
use pgarbor_plan::explain_fmt::{HashTableReport, ScanCounters};
use pgarbor_plan::plan::{HashJoinNode, JoinType, PlanNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::join_key::{join_key_type, widen_join_key};
use pgarbor_types::keycodec::{encode_key_vec, KeyColumn};
use pgarbor_types::physical::max_align;
use pgarbor_types::{Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_exprs, eval_opt_qual};
use crate::hash_join_space::{self, Size};
use crate::memory_model::{hash_mem, raw_minimal_tuple};
use crate::runtime::{Executor, Row, RowSource};

/// One inner (build side) row.
struct InnerEntry {
    row: Row,
    /// Satisfied the residual qual for at least one outer row (Right/Full/RightSemi/RightAnti).
    matched: bool,
}

/// Shared hash table built cooperatively by all participants of a `Gather` (PG `Parallel Hash`).
struct SharedHashState {
    table: HashMap<Vec<u8>, Vec<usize>>,
    rows: Vec<Row>,
    build_arrived: usize,
    built: Option<Arc<SharedBuilt>>,
    probe_arrived: usize,
    aborted: bool,
}

struct SharedBuilt {
    table: HashMap<Vec<u8>, Vec<usize>>,
    rows: Vec<Row>,
    matched: Vec<AtomicBool>,
    report: Option<HashTableReport>,
}

/// Coordinator for one parallel `HashJoin` node under a `Gather`.
pub(crate) struct SharedHashTable {
    participants: usize,
    state: Mutex<SharedHashState>,
    cond: Condvar,
}

fn hash_worker_failed() -> PgError {
    PgError::internal("a parallel worker failed during a hash join")
}

impl SharedHashTable {
    pub(crate) fn new(participants: usize) -> SharedHashTable {
        SharedHashTable {
            participants: participants.max(1),
            state: Mutex::new(SharedHashState {
                table: HashMap::new(),
                rows: Vec::new(),
                build_arrived: 0,
                built: None,
                probe_arrived: 0,
                aborted: false,
            }),
            cond: Condvar::new(),
        }
    }

    fn participants(&self) -> usize {
        self.participants
    }

    /// Wake any participant waiting at the build or probe barrier so errors never deadlock.
    pub(crate) fn abort(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.aborted = true;
            self.cond.notify_all();
        }
    }

    fn build_and_sync(
        &self,
        ex: &mut Executor,
        local_rows: Vec<(Row, Option<Vec<u8>>)>,
        need_tail: bool,
        measure: impl FnOnce(&mut Executor, &[Row]) -> Result<Option<HashTableReport>>,
    ) -> Result<Arc<SharedBuilt>> {
        let finalized = {
            #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            for (row, key) in local_rows {
                match key {
                    Some(key) => {
                        let idx = state.rows.len();
                        state.rows.push(row);
                        state.table.entry(key).or_default().push(idx);
                    }
                    None if need_tail => state.rows.push(row),
                    None => {}
                }
            }
            state.build_arrived += 1;
            if state.build_arrived == self.participants {
                Some((std::mem::take(&mut state.table), std::mem::take(&mut state.rows)))
            } else {
                None
            }
        };
        if let Some((table, rows)) = finalized {
            let report = match measure(ex, &rows) {
                Ok(report) => report,
                Err(err) => {
                    self.abort();
                    return Err(err);
                }
            };
            let matched = (0..rows.len()).map(|_| AtomicBool::new(false)).collect();
            let built = Arc::new(SharedBuilt { table, rows, matched, report });
            #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            state.built = Some(Arc::clone(&built));
            self.cond.notify_all();
            return Ok(built);
        }
        #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
        loop {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if let Some(built) = &state.built {
                return Ok(Arc::clone(built));
            }
            #[cfg(not(target_family = "wasm"))]
            {
                state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
            }
            #[cfg(target_family = "wasm")]
            {
                return Err(hash_worker_failed());
            }
        }
    }

    /// Wait until every participant has finished probing; returns `true` for exactly one
    /// participant (the last to arrive), which emits the unmatched inner rows.
    fn finish_probe(&self, ex: &Executor) -> Result<bool> {
        #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
        if state.aborted {
            ex.check_interrupts()?;
            return Err(hash_worker_failed());
        }
        state.probe_arrived += 1;
        if state.probe_arrived == self.participants {
            self.cond.notify_all();
            return Ok(true);
        }
        loop {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if state.probe_arrived == self.participants {
                return Ok(false);
            }
            #[cfg(not(target_family = "wasm"))]
            {
                state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
            }
            #[cfg(target_family = "wasm")]
            {
                return Err(hash_worker_failed());
            }
        }
    }
}

/// Ensures an early drop (e.g. error or unwind) aborts any sibling waiting at a barrier.
struct SharedHandle {
    table: Arc<SharedHashTable>,
    build_done: bool,
    probe_done: bool,
}

impl Drop for SharedHandle {
    fn drop(&mut self) {
        if !self.build_done || !self.probe_done {
            self.table.abort();
        }
    }
}

/// Backing storage for either a local single-worker table or a shared parallel table.
enum TableData {
    Local { table: HashMap<Vec<u8>, Vec<usize>>, entries: Vec<InnerEntry> },
    Shared(Arc<SharedBuilt>),
}

impl TableData {
    fn empty() -> TableData {
        TableData::Local { table: HashMap::new(), entries: Vec::new() }
    }

    fn len(&self) -> usize {
        match self {
            TableData::Local { entries, .. } => entries.len(),
            TableData::Shared(built) => built.rows.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn bucket(&self, key: &[u8]) -> Option<&[usize]> {
        match self {
            TableData::Local { table, .. } => table.get(key).map(Vec::as_slice),
            TableData::Shared(built) => built.table.get(key).map(Vec::as_slice),
        }
    }

    fn row(&self, idx: usize) -> &[Datum] {
        match self {
            TableData::Local { entries, .. } => &entries[idx].row,
            TableData::Shared(built) => &built.rows[idx],
        }
    }

    fn is_matched(&self, idx: usize) -> bool {
        match self {
            TableData::Local { entries, .. } => entries[idx].matched,
            TableData::Shared(built) => built.matched[idx].load(Ordering::Acquire),
        }
    }

    /// Mark `idx` matched and return `true` iff this call transitioned it from unmatched to matched.
    fn mark_matched(&mut self, idx: usize) -> bool {
        match self {
            TableData::Local { entries, .. } => !std::mem::replace(&mut entries[idx].matched, true),
            TableData::Shared(built) => !built.matched[idx].swap(true, Ordering::AcqRel),
        }
    }

    fn clear_local(&mut self) {
        *self = TableData::empty();
    }

    fn reset_matched_local(&mut self) {
        if let TableData::Local { entries, .. } = self {
            for entry in entries.iter_mut() {
                entry.matched = false;
            }
        }
    }
}

/// The outer row currently being probed.
struct Probe {
    row: Row,
    /// Key bytes of the outer row; `None` when a key value is NULL (no candidates).
    key: Option<Vec<u8>>,
    /// Next position in the candidate bucket.
    next_cand: usize,
    /// Some candidate satisfied the residual qual.
    matched: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Keyless FULL JOIN with constant-false/null qual: emit unmatched inner rows before outer rows,
    /// matching PG 18.7 `Merge Full Join` (`mj_ConstFalseJoin`).
    InnerFirst,
    /// Pull outer rows and probe them.
    Probe,
    /// Outer side exhausted: emit never-matched inner rows (Right/Full).
    Tail,
    /// Exhausted; every further call returns `None`.
    Done,
}

/// The hash join operator. Owns both children and copies of every expression it needs.
struct HashJoinOp {
    join_type: JoinType,
    outer: Box<dyn RowSource>,
    inner: Box<dyn RowSource>,
    outer_keys: Vec<BoundExpr>,
    inner_keys: Vec<BoundExpr>,
    /// One ascending key column per join key, shared by both sides (`encode_key_vec` input).
    key_cols: Vec<KeyColumn>,
    qual: Option<BoundExpr>,
    outer_width: usize,
    inner_width: usize,
    /// Right/Full/RightAnti: NULL-key inner rows are kept in `entries` for the unmatched tail.
    need_tail: bool,
    /// The table in `data` is valid (built and not invalidated by a rescan).
    built: bool,
    /// `Executor::epoch()` observed when the table was built.
    built_epoch: u64,
    data: TableData,
    /// Set when participants of a `Gather` cooperatively build one shared hash table.
    shared: Option<SharedHandle>,
    phase: Phase,
    probe: Option<Probe>,
    /// Output rows produced but not yet returned by `next`.
    pending: VecDeque<Row>,
    /// Cursor over `entries` for the Right/Full tail.
    tail_pos: usize,
    /// Loop counter for interrupt polling (`Executor::tick`).
    ticks: u32,
    /// Pairs the qualification rejected.
    removed: u64,
    /// Whether to look for an outer row before the table is built (PG `ExecHashJoinImpl`, `HJ_BUILD_HASHTABLE`).
    outer_first: bool,
    /// The outer row found so.
    first_outer: Option<Row>,
    /// With statistics: the types of an inner row and the table planned for them.
    measured: Option<(Vec<TypeId>, Size)>,
    report: Option<HashTableReport>,
    /// Single-worker FULL JOIN bucket count (PG `ExecChooseHashTableSize`) used to emit unmatched
    /// inner rows in bucket order (PG `ExecScanHashTableForUnmatched`).
    tail_nbuckets: Option<usize>,
    /// Inner entry indexes sorted by `(bucketno, Reverse(entry_idx))` when `tail_nbuckets` is set.
    tail_order: Vec<usize>,
}

/// Resolve a user-defined base type (e.g. `int8alias1` with `input = int8in`) to its underlying
/// builtin type so hash joins over user-defined alias operators can share the builtin key encoding.
fn alias_builtin_type(env: &dyn TypeEnv, ty: TypeId) -> Option<TypeId> {
    if ty.oid < FIRST_NORMAL_OID {
        return None;
    }
    let info = env.type_info(ty.oid)?;
    if info.typtype != b'b' {
        return None;
    }
    pgarbor_types::io::builtin_with_input(&info.input).map(|b| TypeId::of(b.oid))
}

fn resolve_hash_key_type(env: &dyn TypeEnv, o: TypeId, i: TypeId) -> Option<TypeId> {
    if let Some(ty) = join_key_type(o, i) {
        return Some(ty);
    }
    let oa = alias_builtin_type(env, o).unwrap_or(o);
    let ia = alias_builtin_type(env, i).unwrap_or(i);
    if oa == o && ia == i {
        return None;
    }
    join_key_type(oa, ia)
}

/// Bucket count chosen by PG `ExecChooseHashTableSize` (mirrors `hash_join_space::Size::choose`).
fn choose_hash_buckets(rows: f64, width: usize, base_allowed: usize, skew: bool) -> usize {
    const BUCKET: usize = 8;
    const LARGEST_ALLOC: usize = 0x3fff_ffff;
    let rows = if rows <= 0.0 { 1000.0 } else { rows };
    let tuple = hash_join_space::TUPLE_OVERHEAD + 16 + max_align(width);
    let bytes = rows * tuple as f64;
    let mut table = base_allowed;
    if skew {
        let value = tuple + 8 * 8 + 4 + 16;
        table = table.saturating_sub(table / value * 2 / 100 * value);
    }
    let raw_most = (table / BUCKET).min(LARGEST_ALLOC / BUCKET);
    let most = if raw_most == 0 { 1 } else { 1usize << raw_most.ilog2() }.min(1 << 30);
    let mut buckets = (rows.ceil().min(most as f64) as usize).max(1024).next_power_of_two();
    if bytes + (buckets * BUCKET) as f64 > table as f64 {
        let row = tuple + BUCKET;
        buckets = if table <= row { 1 } else { (table / row).next_power_of_two() }.min(most).next_power_of_two();
    }
    buckets.max(1)
}

impl HashJoinOp {
    /// Validate the key lists and build the operator. Key types are compared by type OID: keycodec
    /// encodes values by OID only, so a typmod difference (`numeric(10,2)` vs `numeric(12,2)`) cannot
    /// change the key bytes. Callers pass `outer_keys`/`inner_keys` in matching order.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn new(
        join_type: JoinType,
        outer: Box<dyn RowSource>,
        inner: Box<dyn RowSource>,
        outer_keys: Vec<BoundExpr>,
        inner_keys: Vec<BoundExpr>,
        qual: Option<BoundExpr>,
        outer_width: usize,
        inner_width: usize,
    ) -> Result<HashJoinOp> {
        Self::new_with_key_types(
            join_type,
            outer,
            inner,
            outer_keys,
            inner_keys,
            qual,
            outer_width,
            inner_width,
            |o, i| join_key_type(o, i),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_key_types(
        join_type: JoinType,
        outer: Box<dyn RowSource>,
        inner: Box<dyn RowSource>,
        outer_keys: Vec<BoundExpr>,
        inner_keys: Vec<BoundExpr>,
        qual: Option<BoundExpr>,
        outer_width: usize,
        inner_width: usize,
        mut key_type: impl FnMut(TypeId, TypeId) -> Option<TypeId>,
    ) -> Result<HashJoinOp> {
        if outer_keys.len() != inner_keys.len() {
            return Err(PgError::internal("hash join key count differs"));
        }
        let mut key_cols = Vec::with_capacity(outer_keys.len());
        for (o, i) in outer_keys.iter().zip(inner_keys.iter()) {
            let Some(ty) = key_type(o.ty, i.ty) else {
                return Err(PgError::internal("hash join key types differ"));
            };
            key_cols.push(KeyColumn::asc(ty));
        }
        Ok(HashJoinOp {
            join_type,
            outer,
            inner,
            outer_keys,
            inner_keys,
            key_cols,
            qual,
            outer_width,
            inner_width,
            need_tail: matches!(join_type, JoinType::Right | JoinType::Full | JoinType::RightAnti),
            built: false,
            built_epoch: 0,
            data: TableData::empty(),
            shared: None,
            phase: Phase::Probe,
            probe: None,
            pending: VecDeque::new(),
            tail_pos: 0,
            ticks: 0,
            removed: 0,
            outer_first: false,
            first_outer: None,
            measured: None,
            report: None,
            tail_nbuckets: None,
            tail_order: Vec::new(),
        })
    }

    /// Whether this is a single-worker keyless `FULL JOIN` with a constant FALSE/NULL join filter.
    /// PG 18.7 plans it as `Merge Full Join` (`mj_ConstFalseJoin`), which emits all unmatched inner
    /// rows before unmatched outer rows.
    fn keyless_inner_first(&self) -> bool {
        self.shared.is_none()
            && self.join_type == JoinType::Full
            && self.outer_keys.is_empty()
            && self.inner_keys.is_empty()
            && matches!(
                &self.qual,
                Some(q) if matches!(q.kind, ExprKind::Const(Datum::Bool(false) | Datum::Null))
            )
    }

    /// Whether the join has no rows, known without one of its inputs. PostgreSQL does not read that input then.
    fn start(&mut self, ex: &mut Executor) -> Result<bool> {
        let pads_outer = matches!(self.join_type, JoinType::Left | JoinType::Full | JoinType::Anti);
        // Every participant of a parallel hash join must join the shared build barrier, even if its
        // own share of outer rows is empty.
        if self.shared.is_none() && !self.need_tail && (pads_outer || self.outer_first) {
            self.first_outer = self.outer.next(ex)?;
            if self.first_outer.is_none() {
                return Ok(true);
            }
        }
        self.build(ex)?;
        if self.keyless_inner_first() {
            self.phase = Phase::InnerFirst;
            self.tail_pos = 0;
        }
        let empty = self.data.is_empty();
        if let Some(handle) = &mut self.shared {
            handle.build_done = true;
            if !self.need_tail || empty {
                handle.probe_done = true;
            }
        }
        Ok(empty && !pads_outer)
    }

    /// Drain the inner child into the local or shared hash table (module docs, "Build").
    fn build(&mut self, ex: &mut Executor) -> Result<()> {
        if let Some(handle) = &self.shared {
            let mut local_rows = Vec::new();
            while let Some(row) = self.inner.next(ex)? {
                ex.tick(&mut self.ticks)?;
                let key = eval_key(ex, &self.inner_keys, &self.key_cols, &row)?;
                if key.is_some() || self.need_tail {
                    local_rows.push((row, key));
                }
            }
            let measured = &self.measured;
            let inner_keys = &self.inner_keys;
            let key_cols = &self.key_cols;
            let built = handle.table.build_and_sync(ex, local_rows, self.need_tail, |ex, rows| {
                measure_rows(ex, measured, inner_keys, key_cols, rows)
            })?;
            self.report = built.report;
            self.data = TableData::Shared(built);
            self.built = true;
            self.built_epoch = ex.epoch();
            return Ok(());
        }
        let mut table: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        let mut entries: Vec<InnerEntry> = Vec::new();
        let tail_nbuckets = self.tail_nbuckets.filter(|_| !self.keyless_inner_first() && self.need_tail);
        let key_types: Vec<TypeId> = self.key_cols.iter().map(|k| k.ty).collect();
        let mut tail_buckets: Vec<(usize, usize)> = Vec::new();
        while let Some(row) = self.inner.next(ex)? {
            ex.tick(&mut self.ticks)?;
            let (encoded, values) = eval_key_with_values(ex, &self.inner_keys, &self.key_cols, &row)?;
            match encoded {
                Some(key) => {
                    let idx = entries.len();
                    entries.push(InnerEntry { row, matched: false });
                    table.entry(key).or_default().push(idx);
                    if let Some(nbuckets) = tail_nbuckets {
                        let hash = hash_join_space::hash_keys(ex, &key_types, &values)?;
                        tail_buckets.push(((hash as usize) & (nbuckets - 1), idx));
                    }
                }
                None => {
                    if self.need_tail {
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        if tail_nbuckets.is_some() {
                            // PG `ExecHashTableInsert` assigns hashvalue = 0 (bucket 0) to NULL keys.
                            tail_buckets.push((0, idx));
                        }
                    }
                }
            }
        }
        self.tail_order = if tail_nbuckets.is_some() {
            tail_buckets.sort_unstable_by_key(|&(bucket, idx)| (bucket, std::cmp::Reverse(idx)));
            tail_buckets.into_iter().map(|(_, idx)| idx).collect()
        } else {
            Vec::new()
        };
        self.built = true;
        self.built_epoch = ex.epoch();
        if self.measured.is_some() {
            let rows: Vec<Row> = entries.iter().map(|e| e.row.clone()).collect();
            if let Some(built) = measure_rows(ex, &self.measured, &self.inner_keys, &self.key_cols, &rows)? {
                self.report = Some(self.report.map_or(built, |before| before.and(built)));
            } else {
                self.report = None;
            }
        }
        self.data = TableData::Local { table, entries };
        Ok(())
    }
}

impl RowSource for HashJoinOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.built && self.phase != Phase::Done && self.start(ex)? {
            self.phase = Phase::Done;
        }
        loop {
            if let Some(row) = self.pending.pop_front() {
                return Ok(Some(row));
            }
            match self.phase {
                Phase::Done => return Ok(None),
                Phase::InnerFirst => {
                    if self.tail_pos < self.data.len() {
                        let i = self.tail_pos;
                        self.tail_pos += 1;
                        let inner = self.data.row(i);
                        let mut row = vec![Datum::Null; self.outer_width];
                        row.extend(inner.iter().cloned());
                        return Ok(Some(row));
                    }
                    self.phase = Phase::Probe;
                    self.tail_pos = 0;
                    continue;
                }
                Phase::Tail => {
                    let limit = if self.tail_order.is_empty() { self.data.len() } else { self.tail_order.len() };
                    while self.tail_pos < limit {
                        let i = if self.tail_order.is_empty() { self.tail_pos } else { self.tail_order[self.tail_pos] };
                        self.tail_pos += 1;
                        if !self.data.is_matched(i) {
                            let inner = self.data.row(i);
                            if self.join_type == JoinType::RightAnti {
                                return Ok(Some(inner.to_vec()));
                            }
                            let mut row = vec![Datum::Null; self.outer_width];
                            row.extend(inner.iter().cloned());
                            return Ok(Some(row));
                        }
                    }
                    self.phase = Phase::Done;
                    return Ok(None);
                }
                Phase::Probe => {}
            }

            ex.tick(&mut self.ticks)?;
            let mut probe = match self.probe.take() {
                Some(p) => p,
                None => match self.first_outer.take().map_or_else(|| self.outer.next(ex), |row| Ok(Some(row)))? {
                    Some(row) => {
                        let key = eval_key(ex, &self.outer_keys, &self.key_cols, &row)?;
                        Probe { row, key, next_cand: 0, matched: false }
                    }
                    None => {
                        if self.need_tail && !self.data.is_empty() && !self.keyless_inner_first() {
                            let emit_tail = match &mut self.shared {
                                Some(handle) => {
                                    let winner = handle.table.finish_probe(ex)?;
                                    handle.probe_done = true;
                                    winner
                                }
                                None => true,
                            };
                            self.phase = if emit_tail { Phase::Tail } else { Phase::Done };
                        } else {
                            self.phase = Phase::Done;
                        }
                        self.tail_pos = 0;
                        continue;
                    }
                },
            };

            // Examine the next candidate of this outer row's bucket (one per loop turn, so output
            // stays lazy and interrupts are polled between candidates). PG's `nodeHash.c` adds each
            // inner tuple at the head of its chain, so the newest inner row is the first candidate.
            // Keyless FULL JOIN stands in for PG's `Merge Full Join`: constant-false/null emits
            // inner rows first and skips probing; otherwise walk forward in scan order.
            let keyless_full = self.join_type == JoinType::Full && self.outer_keys.is_empty() && self.inner_keys.is_empty();
            let cand = if self.keyless_inner_first() {
                None
            } else {
                probe
                    .key
                    .as_ref()
                    .and_then(|k| self.data.bucket(k))
                    .and_then(|bucket| {
                        let at = if keyless_full {
                            Some(probe.next_cand)
                        } else {
                            bucket.len().checked_sub(probe.next_cand + 1)
                        };
                        at.and_then(|i| bucket.get(i))
                    })
                    .copied()
            };
            match cand {
                Some(idx) => {
                    probe.next_cand += 1;
                    // PG `nodeHashjoin.c`: in a right-semijoin, skip inner rows already matched.
                    if self.join_type == JoinType::RightSemi && self.data.is_matched(idx) {
                        self.probe = Some(probe);
                        continue;
                    }
                    let is_match = match &self.qual {
                        None => true,
                        Some(_) => {
                            let combined = concat(&probe.row, self.data.row(idx));
                            eval_opt_qual(ex, &self.qual, &combined)?
                        }
                    };
                    let mut keep = true;
                    self.removed += u64::from(!is_match);
                    if is_match {
                        let first_match = self.data.mark_matched(idx);
                        probe.matched = true;
                        match self.join_type {
                            JoinType::Semi => {
                                self.pending.push_back(std::mem::take(&mut probe.row));
                                keep = false;
                            }
                            JoinType::Anti => {
                                // A match disqualifies the outer row: nothing is emitted for it.
                                keep = false;
                            }
                            JoinType::RightSemi => {
                                // Emit each matching inner row at most once, even across parallel workers.
                                if first_match {
                                    self.pending.push_back(self.data.row(idx).to_vec());
                                }
                            }
                            JoinType::RightAnti => {
                                // Keep scanning the bucket so every matching inner row gets marked.
                            }
                            _ => {
                                let row = concat(&probe.row, self.data.row(idx));
                                self.pending.push_back(row);
                            }
                        }
                    }
                    if keep {
                        self.probe = Some(probe);
                    }
                }
                None => {
                    // Bucket exhausted: this outer row is finished.
                    if !probe.matched {
                        match self.join_type {
                            JoinType::Left | JoinType::Full => {
                                let mut row = probe.row;
                                row.extend(std::iter::repeat_n(Datum::Null, self.inner_width));
                                self.pending.push_back(row);
                            }
                            JoinType::Anti => self.pending.push_back(probe.row),
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        if self.shared.is_some() {
            return Err(PgError::internal("cannot rescan a parallel shared hash join"));
        }
        // The epoch is read before the children are rescanned: their own frames must not count as
        // a change of the build side's inputs. Parameterized rescans always rebuild.
        let reuse = self.built && params.is_empty() && ex.epoch() == self.built_epoch;
        self.outer.rescan(ex, params)?;
        if reuse {
            self.data.reset_matched_local();
        } else {
            self.built = false;
            self.data.clear_local();
            self.tail_order.clear();
            self.inner.rescan(ex, params)?;
        }
        self.phase = if self.keyless_inner_first() { Phase::InnerFirst } else { Phase::Probe };
        self.first_outer = None;
        self.probe = None;
        self.pending.clear();
        self.tail_pos = 0;
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            hash_table: self.report,
            removed_by_join_filter: self.qual.as_ref().map(|_| self.removed),
            ..ScanCounters::default()
        }
    }
}

/// The table PostgreSQL has for `rows`, if statistics are collected.
fn measure_rows(
    ex: &mut Executor,
    measured: &Option<(Vec<TypeId>, Size)>,
    inner_keys: &[BoundExpr],
    key_cols: &[KeyColumn],
    rows: &[Row],
) -> Result<Option<HashTableReport>> {
    let Some((types, size)) = measured else { return Ok(None) };
    let sizes: Option<Vec<usize>> = rows
        .iter()
        .map(|row| raw_minimal_tuple(ex.cx, types, row).map(|tuple| tuple + hash_join_space::TUPLE_OVERHEAD))
        .collect();
    let Some(sizes) = sizes else {
        return Ok(None);
    };
    let key_types: Vec<TypeId> = key_cols.iter().map(|k| k.ty).collect();
    let built = hash_join_space::report(*size, &sizes, || {
        let hash = |row: &Row| {
            let keys = eval_exprs(ex, inner_keys, row)?;
            let keys: Vec<Datum> = keys.into_iter().zip(&key_types).map(|(v, ty)| widen_join_key(v, *ty)).collect();
            hash_join_space::hash_keys(ex, &key_types, &keys)
        };
        rows.iter().map(hash).collect()
    })?;
    Ok(Some(built))
}

/// Key bytes of `row` under `exprs` (module docs), `None` when any key value is NULL. Every key
/// expression is evaluated even after a NULL, as PG evaluates the whole key list.
fn eval_key(ex: &mut Executor, exprs: &[BoundExpr], cols: &[KeyColumn], row: &[Datum]) -> Result<Option<Vec<u8>>> {
    Ok(eval_key_with_values(ex, exprs, cols, row)?.0)
}

fn eval_key_with_values(ex: &mut Executor, exprs: &[BoundExpr], cols: &[KeyColumn], row: &[Datum]) -> Result<(Option<Vec<u8>>, Vec<Datum>)> {
    let mut values: Vec<Datum> = Vec::with_capacity(exprs.len());
    let mut has_null = false;
    for (e, col) in exprs.iter().zip(cols) {
        let v = widen_join_key(eval(ex, e, row)?, col.ty);
        has_null |= v.is_null();
        values.push(v);
    }
    if has_null {
        return Ok((None, values));
    }
    pgarbor_types::keycodec::refuse_indeterminate_hash(cols, &values)?;
    let bytes = encode_key_vec(&ex.se().env, cols, &values)?;
    Ok((Some(bytes), values))
}

/// `left ++ right` as a new row.
fn concat(left: &[Datum], right: &[Datum]) -> Row {
    let mut row = Vec::with_capacity(left.len() + right.len());
    row.extend(left.iter().cloned());
    row.extend(right.iter().cloned());
    row
}

pub fn build_hash_join(node: &PlanNode, n: &HashJoinNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let outer = b.child(&n.outer)?;
    let inner = b.child(&n.inner)?;
    let mut idx = 0;
    let mut op = HashJoinOp::new_with_key_types(
        n.join_type,
        outer,
        inner,
        n.outer_keys.clone(),
        n.inner_keys.clone(),
        n.qual.clone(),
        n.outer.width(),
        n.inner.width(),
        |o, i| {
            let eq = n.eq_ops.get(idx);
            idx += 1;
            if let Some(ty) = join_key_type(o, i) {
                return Some(ty);
            }
            let eq = eq?;
            if b.cx.se.env.families_of(eq.op, 405, 1).is_empty() {
                return None;
            }
            let ty = resolve_hash_key_type(&b.cx.se.env, o, i)?;
            pgarbor_types::compare::has_equality_key(&b.cx.se.env, ty).ok()?.then_some(ty)
        },
    )?;
    op.outer_first = n.outer.est.startup_cost < n.inner.est.total_cost;
    if n.parallel {
        op.shared = b.participant.as_ref().and_then(|p| p.hash_table(node)).map(|table| SharedHandle {
            table,
            build_done: false,
            probe_done: false,
        });
    }
    if n.join_type == JoinType::Full && op.shared.is_none() && !n.outer_keys.is_empty() {
        let skew = matches!(n.outer_keys.as_slice(), [key] if matches!(key.kind, ExprKind::InputRef(_)));
        op.tail_nbuckets = Some(choose_hash_buckets(n.inner.est.rows, n.inner.est.width as usize, hash_mem(b.cx), skew));
    }
    let participants = op.shared.as_ref().map(|h| h.table.participants());
    op.measured = b.stats.is_some().then(|| (n.inner.out_types(), Size::new(b.cx, n, participants)));
    // Keys are equal under the collation of their operator, whatever that of the operands.
    for (key, eq) in op.key_cols.iter_mut().zip(&n.eq_ops) {
        key.collation = eq.collation;
    }
    Ok(Box::new(op))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// In-memory row source; `rescan` restarts it.
    struct VecSource {
        rows: Vec<Row>,
        pos: usize,
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            match self.rows.get(self.pos) {
                Some(r) => {
                    self.pos += 1;
                    Ok(Some(r.clone()))
                }
                None => Ok(None),
            }
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.pos = 0;
            Ok(())
        }
    }

    fn src(rows: Vec<Row>) -> Box<dyn RowSource> {
        Box::new(VecSource { rows, pos: 0 })
    }

    /// `(key int4, payload int4)`; a NULL key when `k` is None.
    fn int_row(k: Option<i32>, payload: i32) -> Row {
        vec![k.map_or(Datum::Null, Datum::Int4), Datum::Int4(payload)]
    }

    /// `(key int4, flag bool)`.
    fn flag_row(k: Option<i32>, flag: bool) -> Row {
        vec![k.map_or(Datum::Null, Datum::Int4), Datum::Bool(flag)]
    }

    /// Run `f` with an executor over an empty in-memory transaction.
    fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let mut txn = MemTxn::new();
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn drain(op: &mut HashJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex)? {
            out.push(r);
        }
        Ok(out)
    }

    /// Hash join over column 0 of both sides (INT4 keys), two-column rows.
    fn join(join_type: JoinType, outer: Vec<Row>, inner: Vec<Row>, qual: Option<BoundExpr>) -> Result<HashJoinOp> {
        HashJoinOp::new(
            join_type,
            src(outer),
            src(inner),
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            qual,
            2,
            2,
        )
    }

    fn run(join_type: JoinType, outer: Vec<Row>, inner: Vec<Row>, qual: Option<BoundExpr>) -> Result<Vec<Row>> {
        let mut op = join(join_type, outer, inner, qual)?;
        with_executor(|ex| drain(&mut op, ex))
    }

    fn cat(a: Row, b: Row) -> Row {
        concat(&a, &b)
    }

    #[test]
    fn mismatched_key_types_are_rejected() {
        let r = HashJoinOp::new(
            JoinType::Inner,
            src(Vec::new()),
            src(Vec::new()),
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            vec![BoundExpr::input_ref(0, TypeId::TEXT)],
            None,
            2,
            2,
        );
        assert!(r.is_err());
    }

    #[test]
    fn key_count_mismatch_is_rejected() {
        let r = HashJoinOp::new(
            JoinType::Inner,
            src(Vec::new()),
            src(Vec::new()),
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            Vec::new(),
            None,
            2,
            2,
        );
        assert!(r.is_err());
    }

    #[test]
    fn inner_join_emits_cross_product_per_key() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22)];
        let got = run(JoinType::Inner, outer, inner, None)?;
        assert_eq!(
            got,
            // The newest inner row of a key comes first, as in PostgreSQL 18.6 (the chain head).
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 21)),
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(1), 11), int_row(Some(1), 21)),
                cat(int_row(Some(1), 11), int_row(Some(1), 20)),
            ]
        );
        Ok(())
    }

    #[test]
    fn left_join_pads_unmatched_outer_rows() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11)];
        let inner = vec![int_row(Some(1), 20)];
        let got = run(JoinType::Left, outer, inner, None)?;
        assert_eq!(
            got,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(3), 11), vec![Datum::Null, Datum::Null]),
            ]
        );
        Ok(())
    }

    #[test]
    fn right_join_emits_unmatched_inner_including_null_keys() -> Result<()> {
        let outer = vec![int_row(Some(1), 10)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
        let got = run(JoinType::Right, outer, inner, None)?;
        let nulls = || vec![Datum::Null, Datum::Null];
        assert_eq!(
            got,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(nulls(), int_row(Some(2), 21)),
                cat(nulls(), int_row(None, 22)),
            ]
        );
        Ok(())
    }

    #[test]
    fn full_join_combines_left_padding_and_right_tail() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11), int_row(None, 12)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
        let got = run(JoinType::Full, outer, inner, None)?;
        let nulls = || vec![Datum::Null, Datum::Null];
        assert_eq!(
            got,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(3), 11), nulls()),
                cat(int_row(None, 12), nulls()),
                cat(nulls(), int_row(Some(2), 21)),
                cat(nulls(), int_row(None, 22)),
            ]
        );
        Ok(())
    }

    #[test]
    fn semi_join_emits_each_outer_row_once() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21)];
        let got = run(JoinType::Semi, outer, inner, None)?;
        assert_eq!(got, vec![int_row(Some(1), 10), int_row(Some(1), 11)]);
        Ok(())
    }

    #[test]
    fn anti_join_emits_rows_without_match() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
        let inner = vec![int_row(Some(1), 20)];
        let got = run(JoinType::Anti, outer, inner, None)?;
        assert_eq!(got, vec![int_row(Some(2), 11), int_row(None, 12)]);
        Ok(())
    }

    #[test]
    fn null_keys_never_match() -> Result<()> {
        let outer = vec![int_row(None, 10)];
        let inner = vec![int_row(None, 20)];
        assert_eq!(run(JoinType::Inner, outer.clone(), inner.clone(), None)?, Vec::<Row>::new());
        assert_eq!(run(JoinType::Anti, outer, inner, None)?, vec![int_row(None, 10)]);
        Ok(())
    }

    #[test]
    fn residual_qual_failing_for_all_candidates_leaves_left_row_unmatched() -> Result<()> {
        // Combined row is [outer key, outer flag, inner key, inner flag]; qual = inner flag.
        let qual = Some(BoundExpr::input_ref(3, TypeId::BOOL));
        let outer = vec![flag_row(Some(1), true)];
        let inner = vec![flag_row(Some(1), false), flag_row(Some(1), false)];
        let got = run(JoinType::Left, outer, inner, qual)?;
        assert_eq!(got, vec![cat(flag_row(Some(1), true), vec![Datum::Null, Datum::Null])]);
        Ok(())
    }

    #[test]
    fn rescan_replays_full_join_output() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21)];
        let mut op = join(JoinType::Full, outer, inner, None)?;
        with_executor(|ex| {
            let first = drain(&mut op, ex)?;
            op.rescan(ex, &[])?;
            let second = drain(&mut op, ex)?;
            assert_eq!(first, second);
            Ok(())
        })
    }

    #[test]
    fn keyless_full_join_matches_pg_merge_full_join_order() -> Result<()> {
        let nulls = || vec![Datum::Null, Datum::Null];
        let outer = vec![int_row(Some(1), 10), int_row(Some(2), 11)];
        let inner = vec![int_row(Some(3), 20), int_row(Some(4), 21)];
        for q in [BoundExpr::bool_const(false), BoundExpr::null(TypeId::BOOL)] {
            let mut op = HashJoinOp::new(
                JoinType::Full,
                src(outer.clone()),
                src(inner.clone()),
                Vec::new(),
                Vec::new(),
                Some(q),
                2,
                2,
            )?;
            let want = vec![
                cat(nulls(), int_row(Some(3), 20)),
                cat(nulls(), int_row(Some(4), 21)),
                cat(int_row(Some(1), 10), nulls()),
                cat(int_row(Some(2), 11), nulls()),
            ];
            with_executor(|ex| {
                assert_eq!(drain(&mut op, ex)?, want);
                assert_eq!(op.removed, 0);
                // Rescan with unchanged epoch reuses the built table and replays inner-first order.
                op.rescan(ex, &[])?;
                assert_eq!(drain(&mut op, ex)?, want);
                Ok(())
            })?;
        }
        // Empty outer and empty inner edge cases with ON FALSE.
        let mut empty_outer = HashJoinOp::new(
            JoinType::Full,
            src(Vec::new()),
            src(inner.clone()),
            Vec::new(),
            Vec::new(),
            Some(BoundExpr::bool_const(false)),
            2,
            2,
        )?;
        assert_eq!(
            with_executor(|ex| drain(&mut empty_outer, ex))?,
            vec![cat(nulls(), int_row(Some(3), 20)), cat(nulls(), int_row(Some(4), 21))]
        );
        let mut empty_inner = HashJoinOp::new(
            JoinType::Full,
            src(outer.clone()),
            src(Vec::new()),
            Vec::new(),
            Vec::new(),
            Some(BoundExpr::bool_const(false)),
            2,
            2,
        )?;
        assert_eq!(
            with_executor(|ex| drain(&mut empty_inner, ex))?,
            vec![cat(int_row(Some(1), 10), nulls()), cat(int_row(Some(2), 11), nulls())]
        );
        // ON TRUE walks the inner bucket in scan order.
        let mut on_true = HashJoinOp::new(
            JoinType::Full,
            src(outer),
            src(inner),
            Vec::new(),
            Vec::new(),
            None,
            2,
            2,
        )?;
        assert_eq!(
            with_executor(|ex| drain(&mut on_true, ex))?,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(3), 20)),
                cat(int_row(Some(1), 10), int_row(Some(4), 21)),
                cat(int_row(Some(2), 11), int_row(Some(3), 20)),
                cat(int_row(Some(2), 11), int_row(Some(4), 21)),
            ]
        );
        Ok(())
    }

    #[test]
    fn right_semi_emits_each_matching_inner_row_once() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12), int_row(None, 13)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22), int_row(None, 23)];
        let got = run(JoinType::RightSemi, outer, inner, None)?;
        // Newest inner row in the bucket is probed first; duplicates are distinct inner rows.
        assert_eq!(got, vec![int_row(Some(1), 21), int_row(Some(1), 20), int_row(Some(1), 20)]);
        Ok(())
    }

    #[test]
    fn right_semi_residual_qual_waits_for_matching_outer() -> Result<()> {
        let qual = Some(BoundExpr::input_ref(1, TypeId::BOOL));
        let outer = vec![flag_row(Some(1), false), flag_row(Some(1), true), flag_row(Some(1), true)];
        let inner = vec![flag_row(Some(1), true)];
        let mut op = join(JoinType::RightSemi, outer, inner, qual)?;
        let got = with_executor(|ex| drain(&mut op, ex))?;
        assert_eq!(got, vec![flag_row(Some(1), true)]);
        // Third outer row skips the already-matched inner row without re-evaluating qual.
        assert_eq!(op.removed, 1);
        Ok(())
    }

    #[test]
    fn right_anti_emits_unmatched_inner_including_null_keys() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(None, 11)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];
        assert_eq!(run(JoinType::RightAnti, outer, inner, None)?, vec![int_row(Some(2), 22), int_row(None, 23)]);
        assert_eq!(
            run(JoinType::RightAnti, Vec::new(), vec![int_row(Some(1), 20), int_row(None, 21)], None)?,
            vec![int_row(Some(1), 20), int_row(None, 21)]
        );
        assert_eq!(run(JoinType::RightAnti, vec![int_row(Some(1), 10)], Vec::new(), None)?, Vec::<Row>::new());
        Ok(())
    }

    #[test]
    fn right_semi_and_right_anti_rescan() -> Result<()> {
        for jt in [JoinType::RightSemi, JoinType::RightAnti] {
            let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11)];
            let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
            let mut op = join(jt, outer, inner, None)?;
            with_executor(|ex| {
                let first = drain(&mut op, ex)?;
                op.rescan(ex, &[])?;
                let second = drain(&mut op, ex)?;
                assert_eq!(first, second);
                Ok(())
            })?;
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn parallel_shared_hash_join_matches_serial() -> Result<()> {
        let sort_key = |r: &Row| format!("{r:?}");
        let inner_all = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(Some(4), 23), int_row(None, 24)];
        let outer_0 = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
        let outer_1 = vec![int_row(Some(1), 13), int_row(Some(3), 14), int_row(None, 15)];
        let mut outer_all = outer_0.clone();
        outer_all.extend(outer_1.clone());

        for jt in [JoinType::Inner, JoinType::Right, JoinType::Full, JoinType::RightSemi, JoinType::RightAnti] {
            let mut expected = run(jt, outer_all.clone(), inner_all.clone(), None)?;
            expected.sort_by_key(sort_key);

            let shared = Arc::new(SharedHashTable::new(2));
            let (mut rows_0, mut rows_1) = (Vec::new(), Vec::new());
            std::thread::scope(|scope| {
                let s0 = Arc::clone(&shared);
                let s1 = Arc::clone(&shared);
                let o0 = outer_0.clone();
                let o1 = outer_1.clone();
                let i0 = inner_all.clone();
                // Worker 0 supplies all inner rows; worker 1 supplies none, proving worker 1 waits
                // at the build barrier and never probes a partial/empty table.
                let t0 = scope.spawn(move || -> Result<Vec<Row>> {
                    let mut op = join(jt, o0, i0, None)?;
                    op.shared = Some(SharedHandle { table: s0, build_done: false, probe_done: false });
                    with_executor(|ex| drain(&mut op, ex))
                });
                let t1 = scope.spawn(move || -> Result<Vec<Row>> {
                    let mut op = join(jt, o1, Vec::new(), None)?;
                    op.shared = Some(SharedHandle { table: s1, build_done: false, probe_done: false });
                    with_executor(|ex| drain(&mut op, ex))
                });
                rows_0 = t0.join().expect("thread 0")?;
                rows_1 = t1.join().expect("thread 1")?;
                Ok::<(), PgError>(())
            })?;
            let mut got = rows_0;
            got.extend(rows_1);
            got.sort_by_key(sort_key);
            assert_eq!(got, expected, "mismatch for join type {jt:?}");
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn parallel_shared_hash_join_abort_wakes_waiter() -> Result<()> {
        let shared = Arc::new(SharedHashTable::new(2));
        let waiter = Arc::clone(&shared);
        std::thread::scope(|scope| {
            let t = scope.spawn(move || {
                with_executor(|ex| waiter.build_and_sync(ex, Vec::new(), false, |_, _| Ok(None)).map(|_| ()))
            });
            std::thread::yield_now();
            shared.abort();
            assert!(t.join().expect("waiter").is_err());
        });
        Ok(())
    }

    #[test]
    fn full_join_tail_follows_pg_bucket_order() -> Result<()> {
        let nulls = || vec![Datum::Null, Datum::Null];
        let outer = vec![int_row(Some(3), 20), int_row(Some(4), 40)];
        let inner = vec![int_row(Some(1), 10), int_row(Some(2), 20), int_row(Some(3), 30)];

        // 1024 buckets (analyzed small table, merge:1000,1013): hash(2)&1023=246 < hash(1)&1023=838.
        let mut op_1024 = join(JoinType::Full, outer.clone(), inner.clone(), None)?;
        op_1024.tail_nbuckets = Some(1024);
        assert_eq!(
            with_executor(|ex| drain(&mut op_1024, ex))?,
            vec![
                cat(int_row(Some(3), 20), int_row(Some(3), 30)),
                cat(int_row(Some(4), 40), nulls()),
                cat(nulls(), int_row(Some(2), 20)),
                cat(nulls(), int_row(Some(1), 10)),
            ]
        );

        // 4096 buckets (unanalyzed default estimate): hash(1)&4095=1862 < hash(2)&4095=3318.
        let mut op_4096 = join(JoinType::Full, outer, inner, None)?;
        op_4096.tail_nbuckets = Some(4096);
        assert_eq!(
            with_executor(|ex| drain(&mut op_4096, ex))?,
            vec![
                cat(int_row(Some(3), 20), int_row(Some(3), 30)),
                cat(int_row(Some(4), 40), nulls()),
                cat(nulls(), int_row(Some(1), 10)),
                cat(nulls(), int_row(Some(2), 20)),
            ]
        );

        // NULL keys land in bucket 0 ahead of non-NULL unmatched buckets.
        let mut with_null = join(
            JoinType::Full,
            vec![int_row(Some(1), 10), int_row(Some(3), 11), int_row(None, 12)],
            vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)],
            None,
        )?;
        with_null.tail_nbuckets = Some(1024);
        assert_eq!(
            with_executor(|ex| drain(&mut with_null, ex))?,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(3), 11), nulls()),
                cat(int_row(None, 12), nulls()),
                cat(nulls(), int_row(None, 22)),
                cat(nulls(), int_row(Some(2), 21)),
            ]
        );
        Ok(())
    }

    #[test]
    fn resolve_hash_key_type_handles_user_alias_base_type() -> Result<()> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        use pgarbor_types::names::TypeName;

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
        let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
        let tn = |name: &str| TypeName {
            schema: None,
            name: name.to_string(),
            quoted: false,
            typmods: Vec::new(),
            deferred_typmod: None,
            array_dims: 0,
            interval_range: None,
        };
        let mut alias_oid = 0;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            let shell = t.create_shell_type(&qn("int8alias1"))?;
            let mk_io = |name: &str, arg: u32, ret: u32, body: &str| pgarbor_catalog::model::Function {
                oid: 0,
                name: name.to_string(),
                namespace: 2200,
                owner: 10,
                kind: pgarbor_catalog::model::FuncKind::Function,
                language: 12,
                args: vec![pgarbor_catalog::model::FuncArg { name: String::new(), type_oid: arg, mode: pgarbor_catalog::model::ArgMode::In, default: None }],
                ret,
                retset: false,
                volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
                strict: true,
                security_definer: false,
                leakproof: false,
                parallel: b's',
                cost: 1.0,
                rows: 0.0,
                support: 0,
                body: body.to_string(),
                probin: None,
                sql_body: None,
                extensions: Vec::new(),
                config: Vec::new(),
                acl: None,
                depends_on: Vec::new(),
            };
            t.create_function(&mk_io("int8alias1in", 2275, shell, "int8in"), false)?;
            t.create_function(&mk_io("int8alias1out", shell, 2275, "int8out"), false)?;
            alias_oid = t.create_base_type(
                &qn("int8alias1"),
                &[
                    def("input", Some(DefVal::Oper(qn("int8alias1in")))),
                    def("output", Some(DefVal::Oper(qn("int8alias1out")))),
                    def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
                ],
            )?;
            Ok(())
        })?;
        assert_eq!(resolve_hash_key_type(&env, TypeId::INT8, TypeId::of(alias_oid)), Some(TypeId::INT8));
        assert_eq!(resolve_hash_key_type(&env, TypeId::INT4, TypeId::TEXT), None);
        Ok(())
    }
}
