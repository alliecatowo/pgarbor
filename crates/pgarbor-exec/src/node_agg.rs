//! Aggregation (lease EXE-19, north-star). PG: `nodeAgg.c`, `parse_agg.c`. Layout: plan.rs
//! `AggregateNode` / `AggCall`. Aggregate state machines: `pgarbor_types::agg` (`make_aggregate`,
//! `AggState::{transition, finalize}`; its module docs define NULL handling: the executor does NOT
//! skip NULL arguments, the aggregate does).
//!
//! ## Output
//! One row per group: `group_keys` values (in `group_keys` order) ++ one finalized value per `aggs`
//! entry ++ (only if `grouping_sets` is `Some`) the grouping mask `Int8` (bit k set = group key k is
//! NOT part of the set that produced the row; keys not in the set output NULL). `having` (executable
//! over the OUTPUT row) filters groups after finalization.
//!
//! ## Strategies
//! * `Plain`: no keys; consumes all input; ALWAYS emits exactly one row (aggregates over an empty
//!   input finalize their empty state: `count` 0, `sum` NULL, ...), subject to `having`.
//! * `Hashed`: `HashMap` from the group key bytes (`keycodec::encode_key_vec` with `KeyColumn::asc(ty)`
//!   for every group key; NULLs form one group) to group state; when `AggSplit::Simple` and every
//!   group key has a PostgreSQL hash operator class (and no record key), emission order mirrors
//!   PG 18.7 `TupleHashTable` (`simplehash.h` + `murmurhash32`). Consume all input first, then emit lazily.
//! * `Sorted`: input is sorted by the keys; consecutive rows with `compare::not_distinct` keys form a
//!   group; emit a group as soon as the next key differs (streaming). Empty input -> no rows (unless
//!   keyless).
//! * Grouping sets (`grouping_sets: Some(sets)`, each set = indexes into `group_keys`): every input
//!   row is aggregated once per set into that set's own hash table; output sets in the listed order,
//!   each set's groups in first-appearance order. The EMPTY set `()` outputs one row even when the
//!   input is empty (all keys NULL, mask all ones); a non-empty set outputs nothing for empty input.
//!
//! ## Per-group state and per-row work
//! For every `AggCall` of a group keep an `AggInstance`:
//! * created when the group is created with `agg::make_aggregate(&AggSpec{agg_oid: call.agg,
//!   arg_types: call.arg_types, result_type: call.result_type, direct_args}, &FuncCtx)`, where
//!   `direct_args` are `call.direct_args` evaluated over the group's FIRST input row. A call with
//!   direct arguments evaluates them, and creates a built-in state, only at finalization;
//!   Catalog aggregates instead use the transition type, initial value and support functions
//!   from the statement's catalog snapshot;
//! * per input row: skip if `call.filter` evaluates to anything but TRUE; evaluate `call.args` over the
//!   row; `star` aggregates (`count(*)`) pass no args;
//! * `distinct`: keep a set of `keycodec` bytes of the argument tuple per group (NULL equals NULL for
//!   this purpose) and skip repeats BEFORE feeding the state. PG implements DISTINCT by sorting, so
//!   the surviving rows are also fed in order: by `order_by`, then by the arguments ascending, NULLS
//!   LAST (aggregates whose result cannot depend on order, such as `count` and `max`, are fed
//!   immediately);
//! * `order_by` non-empty (ordered-set `WITHIN GROUP` or `agg(x ORDER BY ...)`), or DISTINCT with an
//!   order-sensitive aggregate: do not transition yet; buffer `(sort key values, arg values)` per
//!   group and at finalization sort the buffer with
//!   `sortutil::sort_pairs` and feed the sorted rows to `transition`;
//! * otherwise `state.transition(&arg_values, &FuncCtx)` immediately.
//! * Finalize the state, using FINALFUNC when specified for a catalog aggregate.
//!   The `FuncCtx` is built like the evaluator's (`eval_call::with_func_ctx`) with `arg_types =
//! call.arg_types`, `result_type = call.result_type`.
//!   Memory: all groups are held in memory (no spilling in v1). Call `ex.check_interrupts()` at least
//!   every 1024 input rows.
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::rc::Rc;

use pgarbor_catalog::model::{FuncKind, Function};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{AggCall, AggSplit, AggStrategy, AggregateNode, NodeKind, PlanNode, SortKeySpec, WindowCall};
use crate::node_window::WindowInput;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::agg::{make_aggregate, AggSpec, AggState, SortOrder};
use pgarbor_types::numeric::{arith, Numeric};
use pgarbor_types::catalog_data::{builtin_aggregate, builtin_proc, AggKind, ProcKind, AGGREGATES};
use pgarbor_types::context::IoCtx;
use pgarbor_types::{io, registry};
use crate::window_funcs::WinFrame;
use pgarbor_types::compare;
use pgarbor_types::keycodec::{has_record_key, try_encode_hash_key_vec, KeyColumn};
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::BuildCtx;
use crate::context::ExecContext;
use crate::eval::{eval, eval_exprs, eval_opt_qual, eval_qual};
use crate::hash_memory::HashMemory;
use crate::eval_call::{call_collated, call_support_proc, resolve_support_handle, with_collated_ctx};
use crate::memory_model::hash_mem;
use crate::runtime::{Executor, Instrumented, Row, RowSource};
use crate::sortutil::{sort_pairs, SortKeyRt};
use crate::spill::{
    estimate_group_bytes, hash_agg_mem_limit, hash_bytes_u32, hash_choose_num_partitions, HashSpillStats,
    SpillBatchReader, SpillBatchWriter, SpillDiskUsage,
};

#[path = "node_agg_hash.rs"]
mod hash;
pub(crate) use hash::{
    hash_choose_num_buckets, resolve_set_hash_procs, tuple_hash, SimpleHashOrder,
    DEFAULT_HASH_ENTRY_SIZE,
};
use hash::{HashAggSpill, SpillBatch};

#[path = "node_agg_catalog.rs"]
mod catalog;
pub(crate) use catalog::{user_window_aggregate, CatalogCall};

#[path = "node_agg_fast.rs"]
mod fast;
use fast::{
    extract_int_key_datum, int_key_to_datum, FastArg,
    FastIntHashSpec, FastIntHashState,
};

#[path = "node_agg_fast_spec.rs"]
mod fast_spec;
use fast_spec::{FastAgg, FastAggSpec};

#[path = "node_agg_group.rs"]
mod group;
use group::{
    build_call, builtin_equivalent, emit_group, feed_row, find_or_create,
    input_presorted_by, is_stored, keys_match, lookup_group,
    make_set, new_instances, shares_transition,
};

#[path = "node_agg_op.rs"]
mod op;

#[path = "node_agg_fast_op.rs"]
mod fast_op;

/// Grouping masks are `int8` bit sets: at most this many group keys can be told apart.
const MAX_MASK_KEYS: usize = 63;

/// One buffered input row of an ordered aggregate: `(sort key values, argument values)`.
type SortItem = (Vec<Datum>, Vec<Datum>);

/// Whether an aggregate's result can depend on the order it sees distinct values in. Those listed
/// cannot, nor can `sum`/`avg` over exact numbers; everything else (collecting aggregates, float
/// `sum`, user-defined) is assumed to.
fn order_sensitive(agg: pgarbor_common::Oid, arg_types: &[TypeId]) -> bool {
    match builtin_aggregate(agg).map(|a| a.name) {
        Some("count" | "min" | "max" | "bool_and" | "bool_or" | "every" | "bit_and" | "bit_or" | "bit_xor") => false,
        Some("sum" | "avg") => !arg_types
            .iter()
            .all(|t| matches!(t.oid, oids::INT2 | oids::INT4 | oids::INT8 | oids::NUMERIC)),
        _ => true,
    }
}

/// Where one sort key value of a buffered row comes from.
enum KeySource {
    /// An already evaluated argument. DISTINCT keys use this, so a volatile argument runs once.
    Arg(usize),
    /// An `ORDER BY` expression evaluated over the input row.
    Expr(BoundExpr),
}

/// Static, per-call information derived from the plan's `AggCall`.
struct AggCallRt {
    call: AggCall,
    catalog: Option<CatalogCall>,
    /// Sort key sources (`call.order_by`, then the arguments under DISTINCT).
    order_exprs: Vec<KeySource>,
    /// Comparison keys matching `order_exprs`, used to sort the buffer at finalization.
    sort_keys: Vec<SortKeyRt>,
    /// Encoding of the aggregated argument tuple used by DISTINCT.
    /// Input collation.
    collation: Oid,
    distinct_cols: Vec<KeyColumn>,
    /// Whether `distinct_cols` contains a record (or record array) whose shape may vary across rows.
    has_record_distinct: bool,
    /// Earlier call of the same node whose transition state this call shares (PG `find_compatible_aggref`):
    /// this call is not fed, and at finalization it takes that call's transition value.
    share_from: Option<usize>,
}

/// One grouping set: the group-key positions it groups by, their encodings and its mask.
struct SetDef {
    members: Vec<usize>,
    key_cols: Vec<KeyColumn>,
    /// PG hash support procs (`HASHSTANDARD_PROC = 1`) for `key_cols`, when all columns have one.
    hash_procs: Option<Vec<Oid>>,
    mask: i64,
    /// Input columns that are keys outside this set: they are NULL where a direct argument reads them.
    nulled: Vec<usize>,
}

/// State of one aggregate call within one group.
struct AggInstance {
    state: GroupState,
    /// DISTINCT: encoded argument tuples already fed to `state`.
    seen: HashSet<Vec<u8>>,
    /// DISTINCT: seen argument tuples when `has_record_distinct` is true, so anonymous records
    /// with differing shapes can be compared pairwise via `compare::not_distinct` (`rowtypes.c:1036`).
    seen_rows: Option<Vec<Vec<Datum>>>,
    /// DISTINCT: true once an argument tuple fell back to pairwise comparison (`seen_rows`).
    has_unkeyed_seen: bool,
    /// ORDER BY inside the aggregate: rows waiting to be sorted and fed at finalization.
    buf: Vec<SortItem>,
    /// The group's first input row, kept for direct arguments; empty without them.
    direct_row: Vec<Datum>,
}

enum GroupState {
    Builtin(Box<dyn AggState>),
    Catalog { value: Datum, no_transition_value: bool },
    /// A built-in with direct arguments, built from them at finalization.
    Deferred,
}

/// One group: its key values and the state of every aggregate call.
struct Group {
    /// Where a participant of a parallel aggregation first saw the group, in the order of the serial scan.
    place: u64,
    /// One value per `group_keys` entry; NULL for keys outside the grouping set.
    keys: Vec<Datum>,
    insts: Vec<AggInstance>,
}

/// The groups of one grouping set (hash table keyed by the encoded member keys).
#[derive(Default)]
struct SetTable {
    index: HashMap<Vec<u8>, usize>,
    /// Group indices whose key contained an anonymous `record` that could not be encoded by its
    /// declared descriptor (`keycodec::try_encode_hash_key_vec` returned `None`).
    unkeyed: Vec<usize>,
    groups: Vec<Group>,
    /// Tracks PG 18.7 `simplehash` slot order for emission.
    slot_order: Option<SimpleHashOrder>,
    /// Materialized emission order for `slot_order` when draining the set.
    emit_order: Option<Vec<usize>>,
}

/// The aggregation operator (module docs).
struct AggregateOp {
    input: Box<dyn RowSource>,
    /// With grouping sets over keys: how they are computed, and the rows that are still to be returned.
    rollups: Vec<pgarbor_plan::plan::Rollup>,
    queue: std::collections::VecDeque<Row>,
    /// Streaming mode: `Sorted` strategy with keys and no grouping sets.
    sorted_mode: bool,
    keys: Vec<BoundExpr>,
    key_types: Vec<(TypeId, Oid)>,
    calls: Vec<AggCallRt>,
    sets: Vec<SetDef>,
    /// Output the grouping mask column (`grouping_sets` was given).
    grouping: bool,
    having: Option<BoundExpr>,
    ticks: u32,
    // Hashed mode.
    consumed: bool,
    tables: Vec<SetTable>,
    emit_set: usize,
    emit_idx: usize,
    // Sorted (streaming) mode.
    input_done: bool,
    cur: Option<Group>,
    /// Memory of the hash tables, when statistics are collected and it is known. PostgreSQL has none for the empty set.
    memory: Option<HashMemory>,
    /// Groups HAVING rejected.
    removed: u64,
    split: AggSplit,
    /// In a participant: the place in the shared scans its rows come from.
    place: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    /// The final step of a sorted aggregation: the group keys its groups come out ordered by.
    merge: Vec<(usize, SortKeyRt)>,
    /// Shared disk usage tracker for spilled hash aggregation batches.
    spill_disk: SpillDiskUsage,
    /// LIFO stack of spilled batches awaiting refill (PG `hash_batches`).
    spill_batches: Vec<SpillBatch>,
    /// Spilled batch count, peak disk KiB, and peak memory bytes.
    spill_stats: HashSpillStats,
    /// Fast path for keyless scalar aggregates over direct input columns.
    fast_plain: Option<Vec<FastAggSpec>>,
    /// Fast path for single-integer-key HashAgg over direct input columns.
    fast_int_hash: Option<FastIntHashSpec>,
    /// State populated by `fast_int_hash` when active.
    fast_state: FastIntHashState,
    /// Ready output rows emitted by `fast_plain`.
    fast_out: VecDeque<Row>,
}

/// The states one participant of a partial aggregation ended up with.
pub struct PartialGroups(Vec<Group>);

impl PartialGroups {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

pub fn build_aggregate(_node: &PlanNode, n: &AggregateNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let nkeys = n.group_keys.len();
    let grouping = n.grouping_sets.is_some();
    if grouping && nkeys > MAX_MASK_KEYS {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "grouping sets over more than 63 expressions are not supported",
        ));
    }
    let set_lists: Vec<Vec<usize>> = match &n.grouping_sets {
        Some(lists) => lists.clone(),
        None => vec![(0..nkeys).collect()],
    };
    let mut sets = Vec::with_capacity(set_lists.len());
    for members in &set_lists {
        let mut set = make_set(members, &n.group_keys)?;
        if n.split == AggSplit::Simple && matches!(n.strategy, AggStrategy::Hashed) {
            set.hash_procs = resolve_set_hash_procs(&b.cx.se.env, &set.key_cols);
        }
        sets.push(set);
    }
    let sorted_mode = n.split == AggSplit::Simple && !grouping && matches!(n.strategy, AggStrategy::Sorted) && nkeys > 0;
    let mut calls = Vec::with_capacity(n.aggs.len());
    for call in &n.aggs {
        let mut rt = build_call(call);
        rt.has_record_distinct = has_record_key(&b.cx.se.env, &rt.distinct_cols);
        if let Some(builtin) = builtin_equivalent(b.cx, call.agg)? {
            rt.call.agg = builtin;
        } else if builtin_aggregate(call.agg).is_none() {
            let catalog = CatalogCall::resolve(b.cx, call)?;
            // nodeAgg.c does not sort the input of an ordered-set aggregate itself; a transition
            // function written in SQL sees the rows in input order.
            if catalog.ordered_set {
                rt.order_exprs.clear();
                rt.sort_keys.clear();
            }
            rt.catalog = Some(catalog);
        } else {
            crate::perm::require_builtin_privilege(&b.cx.se, call.agg)?;
        }
        // PG 18.7 `aggpresorted`: if the input is already sorted on a DISTINCT aggregate's
        // sort keys, feed unique rows directly during input consumption rather than buffering
        // and sorting them at finalization (preserves transition-function notice order).
        if rt.call.distinct
            && rt.call.order_by.is_empty()
            && !rt.sorts_by_operator()
            && !rt.sort_keys.is_empty()
            && input_presorted_by(n, &rt.sort_keys)
        {
            rt.order_exprs.clear();
            rt.sort_keys.clear();
        }
        calls.push(rt);
    }
    for i in 1..calls.len() {
        let share = (0..i).find(|&j| shares_transition(b.cx, &calls[j], &calls[i]));
        calls[i].share_from = share;
    }
    let memory = if b.stats.is_some() && matches!(n.strategy, AggStrategy::Hashed) {
        let mut hashed = Vec::with_capacity(sets.len());
        let in_table: Vec<bool> = if n.rollups.is_empty() {
            vec![true; sets.len()]
        } else {
            n.rollups.iter().flat_map(|r| std::iter::repeat_n(r.hashed, r.sets)).collect()
        };
        for (i, set) in sets.iter().enumerate().filter(|(i, s)| !s.members.is_empty() && in_table.get(*i) == Some(&true)) {
            hashed.push((set.members.len(), n.expected_groups.get(i).copied().unwrap_or(1.0)));
        }
        let aggs: Vec<AggCall> = calls.iter().map(|c| c.call.clone()).collect();
        let stored: Vec<bool> = aggs.iter().map(|a| a.args.first().is_some_and(|e| is_stored(&n.input, e))).collect();
        HashMemory::new(b.cx, &hashed, &aggs, &stored)
    } else {
        None
    };
    let place = b.participant.as_ref().map(|p| std::sync::Arc::clone(&p.place));
    let mut merge = Vec::new();
    let (source_node, sort_keys) = match &n.input.kind {
        NodeKind::Sort(s)
            if n.split == AggSplit::Final
                && s.limit.is_none()
                && matches!(s.input.kind, NodeKind::Append(_) | NodeKind::Gather(_)) =>
        {
            (&s.input, Some(s.keys.as_slice()))
        }
        _ => (&n.input, None),
    };
    let merged_by = match (sort_keys, &source_node.kind) {
        (Some(keys), _) => keys,
        (None, NodeKind::Gather(g)) => g.merge.as_slice(),
        (None, NodeKind::Append(append)) => append.merge.as_slice(),
        _ => &[],
    };
    if n.split == AggSplit::Final {
        // Append's keys and a Sort sitting between Finalize and Append/Gather are read off the rows of a part,
        // which start with its group keys; the group keys here are the part's own, read off the rows below it.
        // Gather's are written as the group keys are.
        for spec in merged_by {
            let at = match (sort_keys.is_some(), &source_node.kind, &spec.expr.kind) {
                (true, _, ExprKind::InputRef(slot))
                | (false, NodeKind::Append(_), ExprKind::InputRef(slot)) => Some(*slot as usize).filter(|at| *at < nkeys),
                _ => n.group_keys.iter().position(|k| *k == spec.expr),
            };
            if let Some(at) = at {
                merge.push((at, SortKeyRt::from_spec(spec)));
            }
        }
    }
    let input = if sort_keys.is_some() {
        let sort_idx = b.number();
        let stats = b.stats.as_ref().map(Rc::clone);
        let inner = b.child(source_node)?;
        match stats {
            Some(stats) => Box::new(Instrumented::new(Box::new(PassPartialSort { inner }), sort_idx, stats)),
            None => inner,
        }
    } else {
        b.child(&n.input)?
    };
    let hash_mem_limit = hash_mem(b.cx).max(64 << 10);
    let tables: Vec<SetTable> = sets
        .iter()
        .enumerate()
        .map(|(i, set)| {
            let slot_order = set.hash_procs.as_ref().map(|_| {
                let ngroups = n.expected_groups.get(i).copied().unwrap_or(1.0);
                let nbuckets = hash_choose_num_buckets(DEFAULT_HASH_ENTRY_SIZE, ngroups, hash_mem_limit);
                SimpleHashOrder::new(nbuckets)
            });
            SetTable { slot_order, ..SetTable::default() }
        })
        .collect();
    let fast_specs: Option<Vec<FastAggSpec>> = if n.split == AggSplit::Simple
        && !grouping
        && n.rollups.is_empty()
        && sets.len() == 1
        && memory.is_none()
    {
        let snap = b.cx.se.env.snapshot();
        calls
            .iter()
            .map(|c| FastAggSpec::from_call(c, |oid| snap.builtin_routine_acl(oid).is_none()))
            .collect()
    } else {
        None
    };
    let fast_plain = fast_specs.as_ref().filter(|_| sets[0].members.is_empty()).cloned();
    let fast_int_hash = fast_specs.and_then(|aggs| {
        if sets[0].members == [0] && n.group_keys.len() == 1 && n.group_keys[0].collation == 0 {
            let key_ty_oid = n.group_keys[0].ty.oid;
            if matches!(key_ty_oid, oids::INT2 | oids::INT4 | oids::INT8)
                && let ExprKind::InputRef(slot) = n.group_keys[0].kind {
                    return Some(FastIntHashSpec { key_col: slot as usize, key_ty_oid, aggs });
                }
        }
        None
    });
    Ok(Box::new(AggregateOp {
        input,
        rollups: n.rollups.clone(),
        queue: Default::default(),
        sorted_mode,
        keys: n.group_keys.clone(),
        key_types: n.group_keys.iter().map(|k| (k.ty, k.collation)).collect(),
        calls,
        sets,
        grouping,
        having: n.having.clone(),
        ticks: 0,
        consumed: false,
        tables,
        emit_set: 0,
        emit_idx: 0,
        input_done: false,
        cur: None,
        memory,
        removed: 0,
        split: n.split,
        place,
        merge,
        spill_disk: SpillDiskUsage::new(),
        spill_batches: Vec::new(),
        spill_stats: HashSpillStats { batches: 1, ..HashSpillStats::default() },
        fast_plain,
        fast_int_hash,
        fast_state: FastIntHashState::default(),
        fast_out: VecDeque::new(),
    }))
}

/// Pass-through wrapper for a `Sort` node positioned between `Finalize GroupAggregate` and an
/// `Append` or `Gather` yielding partial aggregate states. `AggregateOp::combine` sorts the
/// combined groups by `merge`, while keeping the `Sort` node's stats slot aligned.
struct PassPartialSort {
    inner: Box<dyn RowSource>,
}

impl RowSource for PassPartialSort {
    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<PartialGroups>>> {
        self.inner.take_partial(ex)
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        self.inner.next(ex)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.inner.rescan(ex, params)
    }
}

impl RowSource for AggregateOp {
    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<PartialGroups>>> {
        if self.split != AggSplit::Partial {
            return Ok(None);
        }
        self.consume(ex)?;
        let groups = self.tables.first_mut().map(std::mem::take).map_or_else(Vec::new, |t| t.groups);
        Ok(Some(vec![PartialGroups(groups)]))
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.rollups.is_empty() {
            self.next_rollup(ex)
        } else if self.sorted_mode {
            self.next_sorted(ex)
        } else {
            self.next_hashed(ex)
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)?;
        if let Some(memory) = self.memory.as_mut().filter(|_| self.consumed) {
            memory.clear();
        }
        self.consumed = false;
        self.fast_state.clear();
        self.fast_out.clear();
        for table in self.tables.iter_mut() {
            table.index.clear();
            table.unkeyed.clear();
            table.groups.clear();
            if let Some(order) = table.slot_order.as_mut() {
                order.clear();
            }
            table.emit_order = None;
        }
        self.queue.clear();
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_batches.clear();
        self.spill_disk = SpillDiskUsage::new();
        self.spill_stats = HashSpillStats { batches: 1, ..HashSpillStats::default() };
        self.emit_set = 0;
        self.emit_idx = 0;
        self.input_done = false;
        self.cur = None;
        Ok(())
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.having.as_ref().map(|_| self.removed)
    }

    fn scan_counters(&self) -> ScanCounters {
        let spilled = self.spill_stats.spilled;
        ScanCounters {
            hash_kilobytes: self.memory.as_ref().and_then(HashMemory::kilobytes),
            hash_batches: spilled.then_some(self.spill_stats.batches),
            hash_disk_kilobytes: spilled.then_some(self.spill_stats.disk_kilobytes),
            ..ScanCounters::default()
        }
    }
}

#[path = "node_agg_rollup.rs"]
mod rollup;

#[cfg(test)]
#[path = "node_agg_tests.rs"]
mod tests;
