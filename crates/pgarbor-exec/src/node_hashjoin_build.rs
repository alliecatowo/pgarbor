//! Hash join build side, operator struct, key evaluation, and plan builder.
use std::collections::{HashMap, VecDeque};

use pgarbor_common::{PgError, Result, FIRST_NORMAL_OID};
use pgarbor_plan::explain_fmt::HashTableReport;
use pgarbor_plan::plan::{HashJoinNode, JoinType, PlanNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::join_key::{join_key_type, widen_join_key};
use pgarbor_types::keycodec::{encode_key_vec, KeyColumn};
use pgarbor_types::physical::max_align;
use pgarbor_types::{oids, Datum, TypeId};

use super::{
    batch_of, extract_int_key, hash_int_key, increase_num_batches, increase_num_batches_int,
    FastIntBuildHasher, InnerEntry, Phase, Probe, SharedHandle, SpillState, TableData,
    HASH_ENTRY_OVERHEAD, NO_NEXT,
};
#[cfg(test)]
use super::ProjSlot;
use crate::build::BuildCtx;
use crate::eval::{eval, eval_exprs};
use crate::hash_join_space::{self, Size};
use crate::memory_model::{hash_mem, raw_minimal_tuple};
use crate::runtime::{Executor, Row, RowSource};
use crate::spill::{estimate_row_bytes, hash_bytes_u32};

/// The hash join operator. Owns both children and copies of every expression it needs.
pub(super) struct HashJoinOp {
    pub(super) join_type: JoinType,
    pub(super) outer: Box<dyn RowSource>,
    pub(super) inner: Box<dyn RowSource>,
    pub(super) outer_keys: Vec<BoundExpr>,
    pub(super) inner_keys: Vec<BoundExpr>,
    /// One ascending key column per join key, shared by both sides (`encode_key_vec` input).
    pub(super) key_cols: Vec<KeyColumn>,
    pub(super) qual: Option<BoundExpr>,
    pub(super) outer_width: usize,
    pub(super) inner_width: usize,
    /// Optional direct output projection plan (`FromOuter(i)` / `FromInner(i)`).
    #[cfg(test)]
    pub(super) proj: Option<Vec<ProjSlot>>,
    /// Right/Full/RightAnti: NULL-key inner rows are kept in `entries` for the unmatched tail.
    pub(super) need_tail: bool,
    /// Track `matched` flag on inner rows (only needed by Right/Full/RightSemi/RightAnti).
    pub(super) track_matched: bool,
    /// The table in `data` is valid (built and not invalidated by a rescan).
    pub(super) built: bool,
    /// `Executor::epoch()` observed when the table was built.
    pub(super) built_epoch: u64,
    pub(super) data: TableData,
    /// Set when participants of a `Gather` cooperatively build one shared hash table.
    pub(super) shared: Option<SharedHandle>,
    pub(super) phase: Phase,
    pub(super) probe: Option<Probe>,
    /// Reusable outer row buffer for `next_outer_for_batch` / `next_into`.
    pub(super) probe_buf: Row,
    /// Output rows produced but not yet returned by `next`.
    pub(super) pending: VecDeque<Row>,
    /// Cursor over `entries` for the Right/Full tail.
    pub(super) tail_pos: usize,
    /// Loop counter for interrupt polling (`Executor::tick`).
    pub(super) ticks: u32,
    /// Pairs the qualification rejected.
    pub(super) removed: u64,
    /// Whether to look for an outer row before the table is built (PG `ExecHashJoinImpl`, `HJ_BUILD_HASHTABLE`).
    pub(super) outer_first: bool,
    /// The outer row found so.
    pub(super) first_outer: Option<Row>,
    /// With statistics: the types of an inner row and the table planned for them.
    pub(super) measured: Option<(Vec<TypeId>, Size)>,
    pub(super) report: Option<HashTableReport>,
    /// Accumulated `HashTableReport` from prior builds across rescans.
    pub(super) prior_report: Option<HashTableReport>,
    /// Single-worker FULL JOIN bucket count (PG `ExecChooseHashTableSize`) used to emit unmatched
    /// inner rows in bucket order (PG `ExecScanHashTableForUnmatched`).
    pub(super) tail_nbuckets: Option<usize>,
    /// Inner entry indexes sorted by `(bucketno, Reverse(entry_idx))` when `tail_nbuckets` is set.
    pub(super) tail_order: Vec<usize>,
    /// Override for `work_mem * hash_mem_multiplier` (populated from `ExecContext` in `build_hash_join`).
    pub(super) hash_mem_limit: Option<usize>,
    /// Multi-batch grace hybrid hash join state (native single-worker keyed joins only).
    pub(super) spill: Option<SpillState>,
    /// Fast path for single-integer-key joins: `(outer_col, inner_col)` when both keys are direct
    /// `InputRef`s widening losslessly to `INT2`/`INT4`/`INT8`.
    pub(super) int_key: Option<(usize, usize)>,
    /// Planner estimate of inner rows (for pre-sizing hash table without rehashing).
    pub(super) expected_inner_rows: usize,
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
    pgarbor_types::io::builtin_with_input(info.input).map(|b| TypeId::of(b.oid))
}

pub(super) fn resolve_hash_key_type(env: &dyn TypeEnv, o: TypeId, i: TypeId) -> Option<TypeId> {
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

pub(super) type OuterEntry = (Row, Option<Vec<u8>>, usize);

impl HashJoinOp {
    /// Validate the key lists and build the operator. Key types are compared by type OID: keycodec
    /// encodes values by OID only, so a typmod difference (`numeric(10,2)` vs `numeric(12,2)`) cannot
    /// change the key bytes. Callers pass `outer_keys`/`inner_keys` in matching order.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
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
            #[cfg(test)]
            proj: None,
            need_tail: matches!(join_type, JoinType::Right | JoinType::Full | JoinType::RightAnti),
            track_matched: matches!(join_type, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti),
            built: false,
            built_epoch: 0,
            data: TableData::empty(),
            shared: None,
            phase: Phase::Probe,
            probe: None,
            probe_buf: Vec::new(),
            pending: VecDeque::new(),
            tail_pos: 0,
            ticks: 0,
            removed: 0,
            outer_first: false,
            first_outer: None,
            measured: None,
            report: None,
            prior_report: None,
            tail_nbuckets: None,
            tail_order: Vec::new(),
            hash_mem_limit: None,
            spill: None,
            int_key: None,
            expected_inner_rows: 1024,
        })
    }

    /// Whether multi-batch disk spilling is active for this operator.
    /// Parallel `SharedHashTable`, keyless joins, and `wasm32` stay cleanly in memory.
    fn spill_enabled(&self) -> bool {
        cfg!(not(target_arch = "wasm32")) && self.shared.is_none() && !self.key_cols.is_empty()
    }

    fn init_spill(&self, cx: &crate::context::ExecContext) -> Option<SpillState> {
        if !self.spill_enabled() {
            return None;
        }
        let allowed = self.hash_mem_limit.unwrap_or_else(|| hash_mem(cx));
        let (nbuckets, nbatch) = self.measured.as_ref().map_or((1024, 1), |(_, size)| (size.buckets(), size.batches()));
        Some(SpillState::new(cx, nbuckets, nbatch, allowed))
    }

    pub(super) fn pads_outer(&self) -> bool {
        matches!(self.join_type, JoinType::Left | JoinType::Full | JoinType::Anti)
    }

    /// Whether this is a single-worker keyless `FULL JOIN` with a constant FALSE/NULL join filter.
    /// PG 18.7 plans it as `Merge Full Join` (`mj_ConstFalseJoin`), which emits all unmatched inner
    /// rows before unmatched outer rows.
    pub(super) fn keyless_inner_first(&self) -> bool {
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
    pub(super) fn start(&mut self, ex: &mut Executor) -> Result<bool> {
        let pads_outer = self.pads_outer();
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
        let multi_batch = self.spill.as_ref().is_some_and(|s| s.nbatch > 1);
        if let Some(handle) = &mut self.shared {
            handle.build_done = true;
            if !self.need_tail || empty {
                handle.probe_done = true;
            }
        }
        // In multi-batch mode, batch 0 may be empty while batches 1..nbatch still hold inner rows.
        Ok(empty && !pads_outer && !multi_batch)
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
        if self.shared.is_none()
            && self.key_cols.len() == 1
            && self.key_cols[0].collation == 0
            && matches!(self.key_cols[0].ty.oid, oids::INT2 | oids::INT4 | oids::INT8)
            && matches!(self.outer_keys[0].kind, ExprKind::InputRef(_))
            && matches!(self.inner_keys[0].kind, ExprKind::InputRef(_))
            && matches!(self.outer_keys[0].ty.oid, oids::INT2 | oids::INT4 | oids::INT8)
            && matches!(self.inner_keys[0].ty.oid, oids::INT2 | oids::INT4 | oids::INT8)
            && let (ExprKind::InputRef(oc), ExprKind::InputRef(ic)) = (&self.outer_keys[0].kind, &self.inner_keys[0].kind) {
                self.int_key = Some((*oc as usize, *ic as usize));
                return self.build_int(ex, *ic as usize);
            }
        self.int_key = None;
        let mut table: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        let mut entries: Vec<InnerEntry> = Vec::new();
        let tail_nbuckets = self.tail_nbuckets.filter(|_| !self.keyless_inner_first() && self.need_tail);
        let key_types: Vec<TypeId> = self.key_cols.iter().map(|k| k.ty).collect();
        let mut tail_buckets: Vec<(usize, usize)> = Vec::new();
        let mut measured_sizes: Option<Vec<usize>> = self.measured.as_ref().map(|_| Vec::new());
        let mut measured_hashes: Vec<u32> = Vec::new();
        let mut measure_ok = self.measured.is_some();

        let mut spill = self.init_spill(ex.cx);

        while let Some(row) = self.inner.next(ex)? {
            ex.tick(&mut self.ticks)?;
            let (encoded, values) = eval_key_with_values(ex, &self.inner_keys, &self.key_cols, &row)?;
            if encoded.is_none() && !self.need_tail {
                continue;
            }
            if measure_ok
                && let (Some((types, _)), Some(sizes)) = (&self.measured, &mut measured_sizes) {
                    match raw_minimal_tuple(ex.cx, types, &row) {
                        Some(tuple) => {
                            sizes.push(tuple + hash_join_space::TUPLE_OVERHEAD);
                            let widened: Vec<Datum> =
                                values.iter().cloned().zip(&key_types).map(|(v, ty)| widen_join_key(v, *ty)).collect();
                            measured_hashes.push(hash_join_space::hash_keys(ex, &key_types, &widened)?);
                        }
                        None => measure_ok = false,
                    }
                }
            let hash = encoded.as_deref().map_or(0, hash_bytes_u32);
            if let Some(sp) = spill.as_mut() {
                sp.total_inner_rows += 1;
                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                if b != 0 {
                    sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                    continue;
                }
                let entry_size = estimate_row_bytes(&row)
                    .saturating_add(encoded.as_deref().map_or(0, <[u8]>::len))
                    .saturating_add(HASH_ENTRY_OVERHEAD);
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                if let Some(key) = encoded {
                    table.entry(key).or_default().push(idx);
                    if let Some(nbuckets) = tail_nbuckets
                        && sp.nbatch == 1 {
                            let h = hash_join_space::hash_keys(ex, &key_types, &values)?;
                            tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                        }
                } else if tail_nbuckets.is_some() && sp.nbatch == 1 {
                    // PG `ExecHashTableInsert` assigns hashvalue = 0 (bucket 0) to NULL keys.
                    tail_buckets.push((0, idx));
                }
                sp.entry_hashes.push(hash);
                sp.entry_sizes.push(entry_size);
                sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                sp.record_peak();
                if sp.needs_split() {
                    increase_num_batches(sp, &mut table, &mut entries)?;
                }
            } else {
                match encoded {
                    Some(key) => {
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        table.entry(key).or_default().push(idx);
                        if let Some(nbuckets) = tail_nbuckets {
                            let h = hash_join_space::hash_keys(ex, &key_types, &values)?;
                            tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                        }
                    }
                    None => {
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        if tail_nbuckets.is_some() {
                            tail_buckets.push((0, idx));
                        }
                    }
                }
            }
        }
        let spilled = spill.as_ref().is_some_and(|s| s.nbatch > 1);
        self.tail_order = if !spilled && tail_nbuckets.is_some() {
            tail_buckets.sort_unstable_by_key(|&(bucket, idx)| (bucket, std::cmp::Reverse(idx)));
            tail_buckets.into_iter().map(|(_, idx)| idx).collect()
        } else {
            Vec::new()
        };
        self.built = true;
        self.built_epoch = ex.epoch();
        if let Some((_, size)) = &self.measured {
            if let Some(sizes) = measured_sizes.filter(|_| measure_ok) {
                let built = hash_join_space::report(*size, &sizes, || Ok(measured_hashes))?;
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            } else {
                self.report = None;
            }
        } else if spilled
            && let Some(sp) = &spill {
                let built = sp.report();
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            }
        self.spill = spill;
        self.data = TableData::Local { table, entries };
        Ok(())
    }

    /// Single-integer-key build using `HashMap<i64, usize, FastIntBuildHasher>` + intrusive chain.
    fn build_int(&mut self, ex: &mut Executor, inner_col: usize) -> Result<()> {
        let init_cap = self
            .measured
            .as_ref()
            .map_or(self.expected_inner_rows, |(_, s)| s.buckets().max(self.expected_inner_rows))
            .clamp(16, 1 << 20);
        let mut table: HashMap<i64, usize, FastIntBuildHasher> =
            HashMap::with_capacity_and_hasher(init_cap.min(1 << 20), FastIntBuildHasher);
        let mut next_link: Vec<usize> = Vec::with_capacity(init_cap.min(1 << 20));
        let mut entries: Vec<InnerEntry> = Vec::with_capacity(init_cap.min(1 << 20));
        let mut entry_keys: Vec<Option<i64>> = Vec::new();
        let tail_nbuckets = self.tail_nbuckets.filter(|_| !self.keyless_inner_first() && self.need_tail);
        let key_types: Vec<TypeId> = self.key_cols.iter().map(|k| k.ty).collect();
        let mut tail_buckets: Vec<(usize, usize)> = Vec::new();
        let mut measured_sizes: Option<Vec<usize>> = self.measured.as_ref().map(|_| Vec::new());
        let mut measured_hashes: Vec<u32> = Vec::new();
        let mut measure_ok = self.measured.is_some();

        let mut spill = self.init_spill(ex.cx);

        while let Some(row) = self.inner.next(ex)? {
            ex.tick(&mut self.ticks)?;
            let key = extract_int_key(&row, inner_col)?;
            if key.is_none() && !self.need_tail {
                continue;
            }
            if measure_ok
                && let (Some((types, _)), Some(sizes)) = (&self.measured, &mut measured_sizes) {
                    match raw_minimal_tuple(ex.cx, types, &row) {
                        Some(tuple) => {
                            sizes.push(tuple + hash_join_space::TUPLE_OVERHEAD);
                            let vd = match key {
                                Some(k) => widen_join_key(
                                    match key_types[0].oid {
                                        oids::INT2 => Datum::Int2(k as i16),
                                        oids::INT4 => Datum::Int4(k as i32),
                                        _ => Datum::Int8(k),
                                    },
                                    key_types[0],
                                ),
                                None => Datum::Null,
                            };
                            measured_hashes.push(hash_join_space::hash_keys(ex, &key_types, &[vd])?);
                        }
                        None => measure_ok = false,
                    }
                }
            let hash = hash_int_key(key);
            if let Some(sp) = spill.as_mut() {
                sp.total_inner_rows += 1;
                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                if b != 0 {
                    sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                    continue;
                }
                let entry_size = estimate_row_bytes(&row).saturating_add(HASH_ENTRY_OVERHEAD);
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                entry_keys.push(key);
                if let Some(k) = key {
                    let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                    next_link.push(prev);
                    if let Some(nbuckets) = tail_nbuckets
                        && sp.nbatch == 1 {
                            let vd = match key_types[0].oid {
                                oids::INT2 => Datum::Int2(k as i16),
                                oids::INT4 => Datum::Int4(k as i32),
                                _ => Datum::Int8(k),
                            };
                            let h = hash_join_space::hash_keys(ex, &key_types, &[vd])?;
                            tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                        }
                } else {
                    next_link.push(NO_NEXT);
                    if tail_nbuckets.is_some() && sp.nbatch == 1 {
                        tail_buckets.push((0, idx));
                    }
                }
                sp.entry_hashes.push(hash);
                sp.entry_sizes.push(entry_size);
                sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                sp.record_peak();
                if sp.needs_split() {
                    increase_num_batches_int(sp, &mut table, &mut next_link, &mut entry_keys, &mut entries)?;
                }
            } else {
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                if let Some(k) = key {
                    let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                    next_link.push(prev);
                    if let Some(nbuckets) = tail_nbuckets {
                        let vd = match key_types[0].oid {
                            oids::INT2 => Datum::Int2(k as i16),
                            oids::INT4 => Datum::Int4(k as i32),
                            _ => Datum::Int8(k),
                        };
                        let h = hash_join_space::hash_keys(ex, &key_types, &[vd])?;
                        tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                    }
                } else {
                    next_link.push(NO_NEXT);
                    if tail_nbuckets.is_some() {
                        tail_buckets.push((0, idx));
                    }
                }
            }
        }
        let spilled = spill.as_ref().is_some_and(|s| s.nbatch > 1);
        self.tail_order = if !spilled && tail_nbuckets.is_some() {
            tail_buckets.sort_unstable_by_key(|&(bucket, idx)| (bucket, std::cmp::Reverse(idx)));
            tail_buckets.into_iter().map(|(_, idx)| idx).collect()
        } else {
            Vec::new()
        };
        self.built = true;
        self.built_epoch = ex.epoch();
        if let Some((_, size)) = &self.measured {
            if let Some(sizes) = measured_sizes.filter(|_| measure_ok) {
                let built = hash_join_space::report(*size, &sizes, || Ok(measured_hashes))?;
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            } else {
                self.report = None;
            }
        } else if spilled
            && let Some(sp) = &spill {
                let built = sp.report();
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            }
        self.spill = spill;
        self.data = TableData::LocalInt { table, next_link, entries };
        Ok(())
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
pub(super) fn eval_key(ex: &mut Executor, exprs: &[BoundExpr], cols: &[KeyColumn], row: &[Datum]) -> Result<Option<Vec<u8>>> {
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
    let mem_limit = hash_mem(b.cx);
    op.hash_mem_limit = Some(mem_limit);
    op.expected_inner_rows = (n.inner.est.rows.max(1.0) as usize).clamp(16, 1 << 20);
    if n.join_type == JoinType::Full && op.shared.is_none() && !n.outer_keys.is_empty() {
        let skew = matches!(n.outer_keys.as_slice(), [key] if matches!(key.kind, ExprKind::InputRef(_)));
        op.tail_nbuckets = Some(choose_hash_buckets(n.inner.est.rows, n.inner.est.width as usize, mem_limit, skew));
    }
    let participants = op.shared.as_ref().map(|h| h.table.participants());
    op.measured = b.stats.is_some().then(|| (n.inner.out_types(), Size::new(b.cx, n, participants)));
    // Keys are equal under the collation of their operator, whatever that of the operands.
    for (key, eq) in op.key_cols.iter_mut().zip(&n.eq_ops) {
        key.collation = eq.collation;
    }
    Ok(Box::new(op))
}
