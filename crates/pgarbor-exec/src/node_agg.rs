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
//! The `FuncCtx` is built like the evaluator's (`eval_call::with_func_ctx`) with `arg_types =
//! call.arg_types`, `result_type = call.result_type`.
//! Memory: all groups are held in memory (no spilling in v1). Call `ex.check_interrupts()` at least
//! every 1024 input rows.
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

/// Conservative default hash entry size estimate when no measured average exists yet.
pub(crate) const DEFAULT_HASH_ENTRY_SIZE: f64 = 64.0;

// PG 18.7 `src/include/lib/simplehash.h` constants for `TupleHashTable` ordering.
const SH_FILLFACTOR: f64 = 0.9;
const SH_GROW_MAX_DIB: u32 = 25;
const SH_GROW_MAX_MOVE: u32 = 150;
const SH_GROW_MIN_FILLFACTOR: f64 = 0.1;

/// PG 18.7 `murmurhash32` (`src/include/common/hashfn.h`).
pub(crate) fn murmurhash32(mut h: u32) -> u32 {
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

/// PG 18.7 `hash_choose_num_buckets` (`src/backend/executor/nodeAgg.c:2058`).
pub(crate) fn hash_choose_num_buckets(hashentrysize: f64, ngroups: f64, memory: usize) -> usize {
    let max_nbuckets = ((memory as f64 / hashentrysize) as usize) >> 1;
    let want = (ngroups.max(1.0) as usize).min(max_nbuckets);
    want.max(1)
}

#[derive(Clone, Copy)]
struct SimpleHashSlot {
    hash: u32,
    group: usize,
}

/// Mirrors PG 18.7 `simplehash.h` slot placement and backward iteration order so `HashAggregate`
/// outputs groups in the exact order PG 18.7 `ScanTupleHashTable` produces.
pub(crate) struct SimpleHashOrder {
    initial_buckets: usize,
    slots: Vec<Option<SimpleHashSlot>>,
    members: usize,
    grow_threshold: usize,
}

impl SimpleHashOrder {
    pub(crate) fn new(nbuckets: usize) -> Self {
        let initial_buckets = nbuckets.max(1);
        let size = ((initial_buckets as f64 / SH_FILLFACTOR) as usize).max(2).next_power_of_two();
        let grow_threshold = (size as f64 * SH_FILLFACTOR) as usize;
        Self { initial_buckets, slots: vec![None; size], members: 0, grow_threshold }
    }

    pub(crate) fn clear(&mut self) {
        let size = ((self.initial_buckets as f64 / SH_FILLFACTOR) as usize).max(2).next_power_of_two();
        self.slots.clear();
        self.slots.resize(size, None);
        self.members = 0;
        self.grow_threshold = (size as f64 * SH_FILLFACTOR) as usize;
    }

    pub(crate) fn insert(&mut self, hash: u32, group: usize) {
        loop {
            if self.members >= self.grow_threshold {
                let next = self.slots.len().saturating_mul(2);
                self.grow(next);
            }
            let size = self.slots.len();
            let mask = size - 1;
            let mut curelem = (hash as usize) & mask;
            let mut insertdist: u32 = 0;
            let mut restart = false;

            loop {
                let Some(existing) = self.slots[curelem] else {
                    self.slots[curelem] = Some(SimpleHashSlot { hash, group });
                    self.members += 1;
                    return;
                };
                let curdist = (curelem.wrapping_sub((existing.hash as usize) & mask) & mask) as u32;
                if insertdist > curdist {
                    let mut emptyelem = curelem;
                    let mut emptydist: u32 = 0;
                    loop {
                        emptyelem = (emptyelem + 1) & mask;
                        if self.slots[emptyelem].is_none() {
                            break;
                        }
                        emptydist = emptydist.saturating_add(1);
                        if emptydist > SH_GROW_MAX_MOVE
                            && (self.members as f64 / size as f64) >= SH_GROW_MIN_FILLFACTOR
                        {
                            self.grow_threshold = 0;
                            restart = true;
                            break;
                        }
                    }
                    if restart {
                        break;
                    }
                    let mut moveelem = emptyelem;
                    while moveelem != curelem {
                        let prevelem = moveelem.wrapping_sub(1) & mask;
                        self.slots[moveelem] = self.slots[prevelem];
                        moveelem = prevelem;
                    }
                    self.slots[curelem] = Some(SimpleHashSlot { hash, group });
                    self.members += 1;
                    return;
                }
                curelem = (curelem + 1) & mask;
                insertdist = insertdist.saturating_add(1);
                if insertdist > SH_GROW_MAX_DIB
                    && (self.members as f64 / size as f64) >= SH_GROW_MIN_FILLFACTOR
                {
                    self.grow_threshold = 0;
                    restart = true;
                    break;
                }
            }
            if !restart {
                return;
            }
        }
    }

    fn grow(&mut self, new_size: usize) {
        let old = std::mem::replace(&mut self.slots, vec![None; new_size]);
        let old_size = old.len();
        let start = old.iter().position(Option::is_none).unwrap_or(0);
        let mask = new_size - 1;
        for step in 1..=old_size {
            let idx = (start + step) & (old_size - 1);
            let Some(slot) = old[idx] else { continue };
            let mut curelem = (slot.hash as usize) & mask;
            let mut insertdist: u32 = 0;
            let mut pending = slot;
            loop {
                let Some(existing) = self.slots[curelem] else {
                    self.slots[curelem] = Some(pending);
                    break;
                };
                let curdist = (curelem.wrapping_sub((existing.hash as usize) & mask) & mask) as u32;
                if insertdist > curdist {
                    self.slots[curelem] = Some(pending);
                    pending = existing;
                    insertdist = curdist;
                }
                curelem = (curelem + 1) & mask;
                insertdist = insertdist.saturating_add(1);
            }
        }
        self.grow_threshold = (new_size as f64 * SH_FILLFACTOR) as usize;
    }

    /// PG `SH_START_ITERATE` + `SH_ITERATE`: start at the first empty bucket and walk backwards.
    pub(crate) fn emit_order(&self) -> Vec<usize> {
        let size = self.slots.len();
        let mask = size - 1;
        let Some(start) = self.slots.iter().position(Option::is_none) else {
            return self.slots.iter().filter_map(|s| s.map(|e| e.group)).collect();
        };
        let mut out = Vec::with_capacity(self.members);
        let mut cur = start.wrapping_sub(1) & mask;
        while cur != start {
            if let Some(slot) = self.slots[cur] {
                out.push(slot.group);
            }
            cur = cur.wrapping_sub(1) & mask;
        }
        out
    }
}

/// Resolve the PG hash opclass support proc (`HASHSTANDARD_PROC = 1`) for every key column of a set.
pub(crate) fn resolve_set_hash_procs(env: &pgarbor_catalog::CatalogEnv, key_cols: &[KeyColumn]) -> Option<Vec<Oid>> {
    use pgarbor_catalog::index_am::{support_proc, type_opclass};
    use pgarbor_catalog::model::IndexMethod;
    if key_cols.is_empty() || has_record_key(env, key_cols) {
        return None;
    }
    key_cols
        .iter()
        .map(|col| {
            let base_oid = pgarbor_types::registry::base_type(env, col.ty.oid);
            let opclass = type_opclass(env, base_oid, IndexMethod::Hash.am_oid())?;
            support_proc(env, opclass, 1)
        })
        .collect()
}

/// PG 18.7 `ExecBuildHash32FromAttrs` + `TupleHashTableHash_internal`.
pub(crate) fn tuple_hash(ex: &mut Executor, key_cols: &[KeyColumn], hash_procs: &[Oid], vals: &[Datum]) -> Result<u32> {
    let mut acc: u32 = 0;
    for (i, ((col, &proc), val)) in key_cols.iter().zip(hash_procs).zip(vals).enumerate() {
        if i > 0 {
            acc = acc.rotate_left(1);
        }
        if !val.is_null() {
            let base_oid = pgarbor_types::registry::base_type(&ex.se().env, col.ty.oid);
            let base_ty = if base_oid == col.ty.oid { col.ty } else { TypeId::of(base_oid) };
            let res = call_support_proc(ex, proc, std::slice::from_ref(val), &[base_ty], TypeId::INT4, col.collation)?;
            let h = match res {
                Datum::Int4(v) => v as u32,
                _ => return Err(PgError::internal("hash support function did not return integer")),
            };
            acc = if i == 0 { h } else { acc ^ h };
        }
    }
    Ok(murmurhash32(acc))
}

/// One active spilled partition set for a grouping set (PG `HashAggSpill`).
struct HashAggSpill {
    partitions: Vec<Option<SpillBatchWriter>>,
    counts: Vec<u64>,
    shift: u32,
    mask: u32,
    used_bits: u32,
}

impl HashAggSpill {
    /// PG `hashagg_spill_init`: allocate partition slots and bit mask for the next hash slice.
    fn init(used_bits: u32, input_groups: f64, hash_entry_size: f64, hash_mem_limit: usize) -> (Self, usize) {
        let (npartitions, partition_bits) =
            hash_choose_num_partitions(input_groups, hash_entry_size, used_bits, hash_mem_limit);
        let next_used = used_bits.saturating_add(partition_bits);
        let shift = 32u32.saturating_sub(next_used);
        let mask = if shift < 32 {
            ((npartitions as u32).wrapping_sub(1)) << shift
        } else {
            0
        };
        let mem_limit = hash_agg_mem_limit(hash_mem_limit, npartitions);
        let spill = Self {
            partitions: (0..npartitions).map(|_| None).collect(),
            counts: vec![0; npartitions],
            shift,
            mask,
            used_bits: next_used,
        };
        (spill, mem_limit)
    }

    /// PG `hashagg_spill_tuple`: write `row` and `hash` to the partition selected by `hash`.
    fn spill_tuple(&mut self, disk: &SpillDiskUsage, hash: u32, row: &[Datum]) -> Result<()> {
        let partition = if self.shift < 32 {
            ((hash & self.mask) >> self.shift) as usize
        } else {
            0
        };
        if self.partitions[partition].is_none() {
            self.partitions[partition] = Some(SpillBatchWriter::create(disk.clone())?);
        }
        let writer = self.partitions[partition].as_mut().ok_or_else(|| PgError::internal("missing spill partition writer"))?;
        writer.push(hash, row)?;
        self.counts[partition] += 1;
        Ok(())
    }

    /// PG `hashagg_spill_finish`: convert non-empty partitions into `SpillBatch` work items.
    fn finish(self, setno: usize, batches: &mut Vec<SpillBatch>, stats: &mut HashSpillStats) -> Result<()> {
        for (i, writer) in self.partitions.into_iter().enumerate() {
            if let Some(w) = writer {
                if self.counts[i] > 0 {
                    let reader = w.finish()?;
                    batches.push(SpillBatch { setno, used_bits: self.used_bits, reader });
                    stats.batches += 1;
                }
            }
        }
        Ok(())
    }
}

/// One queued batch of spilled tuples to refill into the hash table (PG `HashAggBatch`).
struct SpillBatch {
    setno: usize,
    used_bits: u32,
    reader: SpillBatchReader,
}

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

/// Support routines are resolved by OID in the same statement snapshot as the aggregate.
pub(crate) struct CatalogCall {
    /// Inverse transition function, set only for the moving-aggregate implementation.
    inverse: Option<SupportFunction>,
    result_type: TypeId,
    /// `aggkind` is ordered-set or hypothetical-set.
    ordered_set: bool,
    initial: Datum,
    transition: SupportFunction,
    combine_fn: Option<SupportFunction>,
    final_fn: Option<SupportFunction>,
    state_type: TypeId,
    transition_types: Vec<TypeId>,
    combine_types: Vec<TypeId>,
    final_types: Vec<TypeId>,
    /// Input collation, which every support function is called with.
    collation: Oid,
}

struct SupportFunction {
    oid: Oid,
    strict: bool,
    user_function: Option<Box<Function>>,
}

impl SupportFunction {
    fn resolve(cx: &ExecContext, oid: Oid, owner: Oid) -> Result<Self> {
        if let Some(p) = builtin_proc(oid) {
            if p.kind != ProcKind::Function || p.retset {
                return Err(PgError::unimplemented("EXE-19", "non-scalar aggregate support function"));
            }
            crate::perm::require_builtin_privilege_as(&cx.se, oid, owner)?;
            return Ok(Self { oid, strict: p.strict, user_function: None });
        }
        let f = crate::plfunc::lookup(cx, oid)?;
        if f.security_definer {
            return Err(PgError::unimplemented("EXE-19", "SECURITY DEFINER aggregate support functions"));
        }
        if f.kind != FuncKind::Function || f.retset {
            return Err(PgError::unimplemented("EXE-19", "non-scalar aggregate support function"));
        }
        // nodeAgg.c checks support-function EXECUTE as the aggregate owner. The
        // function body still runs with the calling statement's role and settings.
        crate::perm::require_function_privilege_as(&cx.se, &f, owner)?;
        Ok(Self { oid, strict: f.strict, user_function: Some(Box::new(f)) })
    }

    fn call(&self, ex: &mut Executor, args: Vec<Datum>, types: &[TypeId], result: TypeId, collation: Oid) -> Result<Datum> {
        if let Some(function) = &self.user_function {
            return crate::plfunc::call_checked_function(
                &mut *ex.cx, function.as_ref().clone(), args, types.to_vec(), result, false, false, collation,
            )
            .map(|output| output.into_scalar());
        }
        let handle = resolve_support_handle(ex, self.oid)?;
        call_collated(ex, &handle, &args, types, result, collation)
    }
}

impl CatalogCall {
    fn resolve(cx: &ExecContext, call: &AggCall) -> Result<Self> {
        let direct: Vec<TypeId> = call.direct_args.iter().map(|a| a.ty).collect();
        let args = call.args.iter().chain(call.order_by.iter().map(|o| &o.expr));
        let collation = args.map(|e| e.collation).find(|c| *c != 0).unwrap_or(0);
        Self::lookup(cx, call.agg, &direct, &call.arg_types, call.result_type, false, collation)
    }

    /// `moving` picks the moving-aggregate implementation (MSFUNC, MSTYPE, MINITCOND, MFINALFUNC)
    /// when the aggregate has one.
    fn lookup(
        cx: &ExecContext,
        agg: Oid,
        direct_types: &[TypeId],
        arg_types: &[TypeId],
        result_type: TypeId,
        moving: bool,
        collation: Oid,
    ) -> Result<Self> {
        let env = &cx.se.env;
        let snap = env.snapshot();
        let def = snap.aggregate_def(agg).ok_or_else(|| {
            PgError::new(SqlState::UNDEFINED_FUNCTION, format!("aggregate with OID {agg} does not exist"))
        })?;
        let function = snap.function(agg)
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for function {agg}")))?;
        crate::perm::require_function_privilege(&cx.se, function)?;

        // A polymorphic state type takes its concrete type from this call's inputs.
        let moving = moving && def.mtransfn != 0 && def.minvtransfn != 0;
        let (transfn, finalfn, mut state_oid, initval, finalextra) = if moving {
            (def.mtransfn, def.mfinalfn, def.mtranstype, &def.minitval, def.mfinalextra)
        } else {
            (def.transfn, def.finalfn, def.transtype, &def.initval, def.finalextra)
        };
        if registry::is_polymorphic(state_oid) {
            let actual: Vec<Oid> = direct_types.iter().chain(arg_types).map(|t| t.oid).collect();
            state_oid = pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(
                env, &actual, &function.in_arg_types(), state_oid,
            )?.1;
        }
        let state_type = TypeId::of(state_oid);
        for ty in std::iter::once(&state_type).chain(arg_types).chain(std::iter::once(&result_type)) {
            // `_record` is pseudo-typed in the catalog but is an ordinary array (it has an element type).
            let info = registry::type_info(env, ty.oid)?;
            if info.typtype == b'p' && info.elem == 0 {
                return Err(PgError::unimplemented("EXE-19", "pseudo-types in user-defined aggregates"));
            }
        }

        let initial = match initval {
            Some(text) => io::input(&IoCtx::new(env, &cx.se.io), state_type, text)?,
            None => Datum::Null,
        };
        let transition = SupportFunction::resolve(cx, transfn, function.owner)?;
        let combine_fn = if !moving && def.combinefn != 0 {
            Some(SupportFunction::resolve(cx, def.combinefn, function.owner)?)
        } else {
            None
        };
        let final_fn = if finalfn == 0 { None } else { Some(SupportFunction::resolve(cx, finalfn, function.owner)?) };
        let inverse = if moving { Some(SupportFunction::resolve(cx, def.minvtransfn, function.owner)?) } else { None };
        let mut transition_types = vec![state_type];
        transition_types.extend_from_slice(arg_types);
        let combine_types = vec![state_type, state_type];
        // The final function receives the state, the direct arguments of an ordered-set
        // aggregate and, with FINALFUNC_EXTRA, a NULL placeholder per aggregated argument.
        let mut final_types = vec![state_type];
        final_types.extend_from_slice(direct_types);
        if finalextra {
            final_types.extend_from_slice(arg_types);
        }
        Ok(Self { ordered_set: def.kind != b'n', inverse, result_type, initial, transition, combine_fn, final_fn, state_type, transition_types, combine_types, final_types, collation })
    }
}

impl AggInstance {
    fn transition(&mut self, ex: &mut Executor, c: &AggCallRt, args: &[Datum]) -> Result<()> {
        match &mut self.state {
            GroupState::Builtin(state) => {
                let args = match crate::json_casts::builder(&c.call.name) {
                    Some(layout) => crate::json_casts::convert_args(ex.cx, layout, args, &c.call.arg_types)?,
                    None => std::borrow::Cow::Borrowed(args),
                };
                let args = &*args;
                with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| state.transition(args, fc))
            }
            GroupState::Deferred => Err(PgError::internal("aggregate with direct arguments has no sort keys")),
            GroupState::Catalog { value, no_transition_value, .. } => {
                let catalog = c.catalog.as_ref().ok_or_else(|| PgError::internal("missing aggregate definition"))?;
                // nodeAgg.c: a strict transition can seed from its first input if INITCOND
                // was omitted. A NULL returned by the transition never re-enables seeding.
                if catalog.transition.strict {
                    if args.iter().any(Datum::is_null) {
                        return Ok(());
                    }
                    if *no_transition_value {
                        *value = args.first().cloned().ok_or_else(|| PgError::internal("missing aggregate seed argument"))?;
                        *no_transition_value = false;
                        return Ok(());
                    }
                    if value.is_null() {
                        return Ok(());
                    }
                }
                let mut values = Vec::with_capacity(args.len() + 1);
                values.push(value.clone());
                values.extend_from_slice(args);
                *value = catalog.transition.call(ex, values, &catalog.transition_types, catalog.state_type, catalog.collation)?;
                *no_transition_value = false;
                Ok(())
            }
        }
    }
}

/// Transition state of a user-defined aggregate over one window frame.
struct MovingState {
    value: Datum,
    no_transition_value: bool,
    /// Rows the state currently includes (rows skipped by a strict function do not count).
    count: usize,
}

impl CatalogCall {
    fn start(&self) -> MovingState {
        MovingState { value: self.initial.clone(), no_transition_value: self.initial.is_null(), count: 0 }
    }

    fn add(&self, ex: &mut Executor, state: &mut MovingState, args: &[Datum]) -> Result<()> {
        if self.transition.strict {
            if args.iter().any(Datum::is_null) {
                return Ok(());
            }
            if state.no_transition_value {
                state.value = args.first().cloned().ok_or_else(|| PgError::internal("missing aggregate seed argument"))?;
                state.no_transition_value = false;
                state.count = 1;
                return Ok(());
            }
            if state.value.is_null() {
                return Ok(());
            }
        }
        let mut values = vec![state.value.clone()];
        values.extend_from_slice(args);
        state.value = self.transition.call(ex, values, &self.transition_types, self.state_type, self.collation)?;
        state.no_transition_value = false;
        state.count += 1;
        if self.inverse.is_some() && state.value.is_null() {
            return Err(PgError::new(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "moving-aggregate transition function must not return null",
            ));
        }
        Ok(())
    }

    /// Remove the oldest row. `false` means the state has to be rebuilt from the frame.
    fn remove(&self, ex: &mut Executor, state: &mut MovingState, args: &[Datum]) -> Result<bool> {
        let Some(inverse) = &self.inverse else { return Ok(false) };
        if self.transition.strict && args.iter().any(Datum::is_null) {
            return Ok(true);
        }
        if state.count <= 1 {
            *state = self.start();
            return Ok(true);
        }
        let mut values = vec![state.value.clone()];
        values.extend_from_slice(args);
        state.value = inverse.call(ex, values, &self.transition_types, self.state_type, self.collation)?;
        state.count -= 1;
        Ok(!state.value.is_null())
    }

    fn finish(&self, ex: &mut Executor, value: &Datum, direct: &[Datum]) -> Result<Datum> {
        let Some(final_fn) = &self.final_fn else { return Ok(value.clone()) };
        // FINALFUNC_EXTRA receives NULL placeholders, even for a nonempty group.
        let mut args = vec![value.clone()];
        args.extend_from_slice(direct);
        args.resize(self.final_types.len(), Datum::Null);
        final_fn.call(ex, args, &self.final_types, self.result_type, self.collation)
    }
}

/// Result of a user-defined aggregate window call for every row of a partition. A frame whose head
/// moves uses the moving-aggregate functions, as nodeWindowAgg.c does; `head_moves` is false when
/// the call may not use them. With `peers_share_result` (the frame ends at CURRENT ROW or UNBOUNDED
/// FOLLOWING and excludes nothing) a row whose frame has the same head as the previous one and
/// already covers it takes that result without another final-function call. `restarts` reads every
/// frame again from its rows.
pub(crate) fn user_window_aggregate(
    ex: &mut Executor,
    call: &WindowCall,
    head_moves: bool,
    peers_share_result: bool,
    restarts: bool,
    input: &WindowInput,
    frames: &[WinFrame],
) -> Result<Vec<Datum>> {
    let collation = call.args.first().map_or(0, |a| a.collation);
    let catalog = CatalogCall::lookup(ex.cx, call.func, &[], &call.arg_types, call.result_type, head_moves, collation)?;
    let mut out: Vec<Datum> = Vec::with_capacity(frames.len());
    let mut state = catalog.start();
    // The state covers `[lo, hi)`.
    let (mut lo, mut hi) = (0usize, 0usize);
    let mut counter = 0u32;
    for (current, f) in frames.iter().enumerate() {
        if peers_share_result && f.start == lo && current < hi {
            if let Some(previous) = out.last().cloned() {
                out.push(previous);
                continue;
            }
        }
        // A head that moved needs the inverse function, even when FILTER rejected every row that
        // left (nodeWindowAgg.c restarts such a frame).
        let head_kept = f.start == lo || (catalog.inverse.is_some() && f.start > lo && f.start < hi);
        let mut reuse = !restarts && f.excluded.is_empty() && head_kept && f.end >= hi;
        if reuse {
            for row in lo..f.start {
                let Some(args) = input.args(ex, row)? else { continue };
                if !catalog.remove(ex, &mut state, &args)? {
                    reuse = false;
                    break;
                }
            }
        }
        if !reuse {
            state = catalog.start();
            hi = f.start;
        }
        for row in hi..f.end {
            ex.tick(&mut counter)?;
            if f.excluded.binary_search(&row).is_err() {
                if let Some(args) = input.args(ex, row)? {
                    catalog.add(ex, &mut state, &args)?;
                }
            }
        }
        // A state built around excluded rows cannot be extended.
        (lo, hi) = if f.excluded.is_empty() { (f.start, f.end) } else { (usize::MAX, usize::MAX) };
        out.push(catalog.finish(ex, &state.value, &[])?);
    }
    Ok(out)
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

/// Fast deterministic hasher for integer hash-table keys (no SipHash overhead).
#[derive(Clone, Copy, Default)]
struct FastIntBuildHasher;

struct FastIntHasher(u64);

impl BuildHasher for FastIntBuildHasher {
    type Hasher = FastIntHasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastIntHasher(0)
    }
}

impl Hasher for FastIntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b);
        }
        self.0 = h;
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, mut x: u64) {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        self.0 = x ^ (x >> 31);
    }
}

/// Unboxed binary arithmetic operator supported directly inside [`FastAggSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastBinOp {
    Add,
    Sub,
    Mul,
}

/// Argument source for [`FastAggSpec`]: either a direct input slot or a strict checked binary
/// arithmetic expression over two input slots with exact PG 18.7 overflow/underflow/NULL semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastArg {
    Col(usize),
    Int4Op { op: FastBinOp, lhs: usize, rhs: usize },
    Int8Op { op: FastBinOp, lhs: usize, rhs: usize },
    Float8Op { op: FastBinOp, lhs: usize, rhs: usize },
}

impl FastArg {
    fn from_expr(expr: &BoundExpr, is_default_acl: &impl Fn(Oid) -> bool) -> Option<Self> {
        match &expr.kind {
            ExprKind::InputRef(slot) => Some(Self::Col(*slot as usize)),
            ExprKind::Op(op) => {
                if op.args.len() != 2
                    || !op.op.strict
                    || op.op.collation != 0
                    || op.op.proc >= crate::eval_call::FIRST_USER_OID
                    || !is_default_acl(op.op.proc)
                {
                    return None;
                }
                let (ExprKind::InputRef(lhs), ExprKind::InputRef(rhs)) = (&op.args[0].kind, &op.args[1].kind) else {
                    return None;
                };
                let (lhs, rhs) = (*lhs as usize, *rhs as usize);
                let l_oid = op.args[0].ty.oid;
                let r_oid = op.args[1].ty.oid;
                let res_oid = expr.ty.oid;
                let prosrc = builtin_proc(op.op.proc)?.prosrc;
                match (prosrc, l_oid, r_oid, res_oid) {
                    ("int4pl", oids::INT4, oids::INT4, oids::INT4) => {
                        Some(Self::Int4Op { op: FastBinOp::Add, lhs, rhs })
                    }
                    ("int4mi", oids::INT4, oids::INT4, oids::INT4) => {
                        Some(Self::Int4Op { op: FastBinOp::Sub, lhs, rhs })
                    }
                    ("int4mul", oids::INT4, oids::INT4, oids::INT4) => {
                        Some(Self::Int4Op { op: FastBinOp::Mul, lhs, rhs })
                    }
                    ("int8pl", oids::INT8, oids::INT8, oids::INT8) => {
                        Some(Self::Int8Op { op: FastBinOp::Add, lhs, rhs })
                    }
                    ("int8mi", oids::INT8, oids::INT8, oids::INT8) => {
                        Some(Self::Int8Op { op: FastBinOp::Sub, lhs, rhs })
                    }
                    ("int8mul", oids::INT8, oids::INT8, oids::INT8) => {
                        Some(Self::Int8Op { op: FastBinOp::Mul, lhs, rhs })
                    }
                    ("float8pl", oids::FLOAT8, oids::FLOAT8, oids::FLOAT8) => {
                        Some(Self::Float8Op { op: FastBinOp::Add, lhs, rhs })
                    }
                    ("float8mi", oids::FLOAT8, oids::FLOAT8, oids::FLOAT8) => {
                        Some(Self::Float8Op { op: FastBinOp::Sub, lhs, rhs })
                    }
                    ("float8mul", oids::FLOAT8, oids::FLOAT8, oids::FLOAT8) => {
                        Some(Self::Float8Op { op: FastBinOp::Mul, lhs, rhs })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    #[inline]
    fn eval_int4(self, row: &[Datum]) -> Result<Option<i32>> {
        match self {
            Self::Col(col) => match row.get(col) {
                Some(Datum::Int4(v)) => Ok(Some(*v)),
                Some(Datum::Null) | None => Ok(None),
                Some(other) => Err(PgError::internal(format!("expected Int4, got {other:?}"))),
            },
            Self::Int4Op { op, lhs, rhs } => {
                let (Some(Datum::Int4(a)), Some(Datum::Int4(b))) = (row.get(lhs), row.get(rhs)) else {
                    return if matches!(row.get(lhs), Some(Datum::Null) | None)
                        || matches!(row.get(rhs), Some(Datum::Null) | None)
                    {
                        Ok(None)
                    } else {
                        Err(PgError::internal("expected Int4 operands for fast aggregate op"))
                    };
                };
                let r = match op {
                    FastBinOp::Add => a.checked_add(*b),
                    FastBinOp::Sub => a.checked_sub(*b),
                    FastBinOp::Mul => a.checked_mul(*b),
                };
                r.map(Some)
                    .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))
            }
            _ => Err(PgError::internal("mismatched fast aggregate argument kind (expected Int4)")),
        }
    }

    #[inline]
    fn eval_int8(self, row: &[Datum]) -> Result<Option<i64>> {
        match self {
            Self::Col(col) => match row.get(col) {
                Some(Datum::Int8(v)) => Ok(Some(*v)),
                Some(Datum::Null) | None => Ok(None),
                Some(other) => Err(PgError::internal(format!("expected Int8, got {other:?}"))),
            },
            Self::Int8Op { op, lhs, rhs } => {
                let (Some(Datum::Int8(a)), Some(Datum::Int8(b))) = (row.get(lhs), row.get(rhs)) else {
                    return if matches!(row.get(lhs), Some(Datum::Null) | None)
                        || matches!(row.get(rhs), Some(Datum::Null) | None)
                    {
                        Ok(None)
                    } else {
                        Err(PgError::internal("expected Int8 operands for fast aggregate op"))
                    };
                };
                let r = match op {
                    FastBinOp::Add => a.checked_add(*b),
                    FastBinOp::Sub => a.checked_sub(*b),
                    FastBinOp::Mul => a.checked_mul(*b),
                };
                r.map(Some)
                    .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))
            }
            _ => Err(PgError::internal("mismatched fast aggregate argument kind (expected Int8)")),
        }
    }

    #[inline]
    fn eval_float8(self, row: &[Datum]) -> Result<Option<f64>> {
        match self {
            Self::Col(col) => match row.get(col) {
                Some(Datum::Float8(v)) => Ok(Some(*v)),
                Some(Datum::Null) | None => Ok(None),
                Some(other) => Err(PgError::internal(format!("expected Float8, got {other:?}"))),
            },
            Self::Float8Op { op, lhs, rhs } => {
                let (Some(Datum::Float8(a)), Some(Datum::Float8(b))) = (row.get(lhs), row.get(rhs)) else {
                    return if matches!(row.get(lhs), Some(Datum::Null) | None)
                        || matches!(row.get(rhs), Some(Datum::Null) | None)
                    {
                        Ok(None)
                    } else {
                        Err(PgError::internal("expected Float8 operands for fast aggregate op"))
                    };
                };
                let (a, b) = (*a, *b);
                let r = match op {
                    FastBinOp::Add => a + b,
                    FastBinOp::Sub => a - b,
                    FastBinOp::Mul => a * b,
                };
                if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
                    return Err(PgError::new(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "value out of range: overflow",
                    ));
                }
                if matches!(op, FastBinOp::Mul) && r == 0.0 && a != 0.0 && b != 0.0 {
                    return Err(PgError::new(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "value out of range: underflow",
                    ));
                }
                Ok(Some(r))
            }
            _ => Err(PgError::internal("mismatched fast aggregate argument kind (expected Float8)")),
        }
    }

    #[inline]
    fn eval_is_non_null(self, row: &[Datum]) -> Result<bool> {
        match self {
            Self::Col(col) => Ok(row.get(col).is_some_and(|d| !matches!(d, Datum::Null))),
            Self::Int4Op { .. } => Ok(self.eval_int4(row)?.is_some()),
            Self::Int8Op { .. } => Ok(self.eval_int8(row)?.is_some()),
            Self::Float8Op { .. } => Ok(self.eval_float8(row)?.is_some()),
        }
    }
}

/// Unboxed scalar aggregate specification for common non-DISTINCT, non-FILTER, non-ORDER-BY
/// aggregates reading directly from an input column slot or checked binary arithmetic expression.
#[derive(Clone, Copy, Debug)]
enum FastAggSpec {
    CountStar,
    CountCol { arg: FastArg },
    SumInt4 { arg: FastArg },
    SumInt8 { arg: FastArg },
    SumFloat8 { arg: FastArg },
    AvgInt4 { arg: FastArg },
    AvgInt8 { arg: FastArg },
    AvgFloat8 { arg: FastArg },
    MinInt4 { arg: FastArg },
    MaxInt4 { arg: FastArg },
    MinInt8 { arg: FastArg },
    MaxInt8 { arg: FastArg },
    MinFloat8 { arg: FastArg },
    MaxFloat8 { arg: FastArg },
}

/// Unboxed scalar aggregate accumulator preserving exact PG 18.7 NULL/overflow/numeric/NaN/-0.0 semantics.
enum FastAgg {
    Count { n: i64 },
    SumInt4 { sum: i128, has: bool },
    SumInt8 { sum: i128, has: bool, overflow: Option<Box<Numeric>> },
    AvgInt { sum: i128, n: i64, overflow: Option<Box<Numeric>> },
    SumFloat8 { cur: Option<f64> },
    AvgFloat8 { n: i64, sx: f64, sxx: f64 },
    MinInt4 { cur: Option<i32> },
    MaxInt4 { cur: Option<i32> },
    MinInt8 { cur: Option<i64> },
    MaxInt8 { cur: Option<i64> },
    MinFloat8 { cur: Option<f64> },
    MaxFloat8 { cur: Option<f64> },
}

impl FastAggSpec {
    fn from_call(c: &AggCallRt, is_default_acl: impl Fn(Oid) -> bool) -> Option<Self> {
        if c.catalog.is_some()
            || c.share_from.is_some()
            || c.call.filter.is_some()
            || c.call.distinct
            || !c.call.order_by.is_empty()
            || !c.call.direct_args.is_empty()
            || !c.sort_keys.is_empty()
            || c.collation != 0
        {
            return None;
        }
        let name = builtin_aggregate(c.call.agg)?.name;
        let res = c.call.result_type.oid;
        if c.call.star {
            return (name == "count" && res == oids::INT8).then_some(Self::CountStar);
        }
        if c.call.args.len() != 1 || c.call.arg_types.len() != 1 {
            return None;
        }
        let arg = FastArg::from_expr(&c.call.args[0], &is_default_acl)?;
        let arg_ty = c.call.arg_types[0].oid;
        match (name, arg_ty, res) {
            ("count", _, oids::INT8) => Some(Self::CountCol { arg }),
            ("sum", oids::INT4, oids::INT8) => Some(Self::SumInt4 { arg }),
            ("sum", oids::INT8, oids::NUMERIC) => Some(Self::SumInt8 { arg }),
            ("sum", oids::FLOAT8, oids::FLOAT8) => Some(Self::SumFloat8 { arg }),
            ("avg", oids::INT4, oids::NUMERIC) => Some(Self::AvgInt4 { arg }),
            ("avg", oids::INT8, oids::NUMERIC) => Some(Self::AvgInt8 { arg }),
            ("avg", oids::FLOAT8, oids::FLOAT8) => Some(Self::AvgFloat8 { arg }),
            ("min", oids::INT4, oids::INT4) => Some(Self::MinInt4 { arg }),
            ("max", oids::INT4, oids::INT4) => Some(Self::MaxInt4 { arg }),
            ("min", oids::INT8, oids::INT8) => Some(Self::MinInt8 { arg }),
            ("max", oids::INT8, oids::INT8) => Some(Self::MaxInt8 { arg }),
            ("min", oids::FLOAT8, oids::FLOAT8) => Some(Self::MinFloat8 { arg }),
            ("max", oids::FLOAT8, oids::FLOAT8) => Some(Self::MaxFloat8 { arg }),
            _ => None,
        }
    }

    #[inline]
    fn init(self) -> FastAgg {
        match self {
            Self::CountStar | Self::CountCol { .. } => FastAgg::Count { n: 0 },
            Self::SumInt4 { .. } => FastAgg::SumInt4 { sum: 0, has: false },
            Self::SumInt8 { .. } => FastAgg::SumInt8 { sum: 0, has: false, overflow: None },
            Self::AvgInt4 { .. } | Self::AvgInt8 { .. } => FastAgg::AvgInt { sum: 0, n: 0, overflow: None },
            Self::SumFloat8 { .. } => FastAgg::SumFloat8 { cur: None },
            Self::AvgFloat8 { .. } => FastAgg::AvgFloat8 { n: 0, sx: 0.0, sxx: 0.0 },
            Self::MinInt4 { .. } => FastAgg::MinInt4 { cur: None },
            Self::MaxInt4 { .. } => FastAgg::MaxInt4 { cur: None },
            Self::MinInt8 { .. } => FastAgg::MinInt8 { cur: None },
            Self::MaxInt8 { .. } => FastAgg::MaxInt8 { cur: None },
            Self::MinFloat8 { .. } => FastAgg::MinFloat8 { cur: None },
            Self::MaxFloat8 { .. } => FastAgg::MaxFloat8 { cur: None },
        }
    }

    /// If every spec is either `CountStar` or references the exact same direct input column,
    /// returns `Ok(Some(col))` (`None` = `CountStar` only). Returns `Err(())` if ineligible.
    fn single_col_of_specs(specs: &[FastAggSpec]) -> std::result::Result<Option<usize>, ()> {
        let mut col: Option<usize> = None;
        for spec in specs {
            let arg = match *spec {
                FastAggSpec::CountStar => continue,
                FastAggSpec::CountCol { arg }
                | FastAggSpec::SumInt4 { arg }
                | FastAggSpec::SumInt8 { arg }
                | FastAggSpec::SumFloat8 { arg }
                | FastAggSpec::AvgInt4 { arg }
                | FastAggSpec::AvgInt8 { arg }
                | FastAggSpec::AvgFloat8 { arg }
                | FastAggSpec::MinInt4 { arg }
                | FastAggSpec::MaxInt4 { arg }
                | FastAggSpec::MinInt8 { arg }
                | FastAggSpec::MaxInt8 { arg }
                | FastAggSpec::MinFloat8 { arg }
                | FastAggSpec::MaxFloat8 { arg } => arg,
            };
            match arg {
                FastArg::Col(c) => match col {
                    None => col = Some(c),
                    Some(prev) if prev == c => {}
                    Some(_) => return Err(()),
                },
                _ => return Err(()),
            }
        }
        Ok(col)
    }

    /// Step an unboxed scalar value decoded directly from v1 tuple bytes `(tag, bits)`.
    /// Returns `Ok(false)` when `tag` does not match the expected type (caller falls back to
    /// `next_into` without consuming this row).
    #[inline]
    fn step_scalar(self, acc: &mut FastAgg, tag: u8, bits: u64) -> Result<bool> {
        match (self, acc) {
            (Self::CountStar, FastAgg::Count { n }) => *n += 1,
            (Self::CountCol { .. }, FastAgg::Count { n }) => {
                if tag != 0x00 {
                    *n += 1;
                }
            }
            (Self::SumInt4 { .. }, FastAgg::SumInt4 { sum, has }) => match tag {
                0x00 => {}
                0x04 => {
                    *sum += i128::from(bits as u32 as i32);
                    *has = true;
                }
                _ => return Ok(false),
            },
            (Self::SumInt8 { .. }, FastAgg::SumInt8 { sum, has, overflow }) => match tag {
                0x00 => {}
                0x05 => {
                    let v = bits as i64;
                    *has = true;
                    if let Some(num) = overflow.as_mut() {
                        **num = arith::add(num, &Numeric::from_i64(v))?;
                    } else if let Some(s) = sum.checked_add(i128::from(v)) {
                        *sum = s;
                    } else {
                        *overflow = Some(Box::new(arith::add(&Numeric::from_i128(*sum), &Numeric::from_i64(v))?));
                    }
                }
                _ => return Ok(false),
            },
            (Self::AvgInt4 { .. }, FastAgg::AvgInt { sum, n, .. }) => match tag {
                0x00 => {}
                0x04 => {
                    *sum += i128::from(bits as u32 as i32);
                    *n += 1;
                }
                _ => return Ok(false),
            },
            (Self::AvgInt8 { .. }, FastAgg::AvgInt { sum, n, overflow }) => match tag {
                0x00 => {}
                0x05 => {
                    let v = bits as i64;
                    *n += 1;
                    if let Some(num) = overflow.as_mut() {
                        **num = arith::add(num, &Numeric::from_i64(v))?;
                    } else if let Some(s) = sum.checked_add(i128::from(v)) {
                        *sum = s;
                    } else {
                        *overflow = Some(Box::new(arith::add(&Numeric::from_i128(*sum), &Numeric::from_i64(v))?));
                    }
                }
                _ => return Ok(false),
            },
            (Self::SumFloat8 { .. }, FastAgg::SumFloat8 { cur }) => match tag {
                0x00 => {}
                0x07 => {
                    let v = f64::from_bits(bits);
                    *cur = Some(match *cur {
                        None => v,
                        Some(s) => {
                            let r = s + v;
                            if r.is_infinite() && !s.is_infinite() && !v.is_infinite() {
                                return Err(PgError::new(
                                    SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                                    "value out of range: overflow",
                                ));
                            }
                            r
                        }
                    });
                }
                _ => return Ok(false),
            },
            (Self::AvgFloat8 { .. }, FastAgg::AvgFloat8 { n, sx, sxx }) => match tag {
                0x00 => {}
                0x07 => {
                    let v = f64::from_bits(bits);
                    let prev_n = *n as f64;
                    let next_n = prev_n + 1.0;
                    let next_sx = *sx + v;
                    let mut next_sxx = *sxx;
                    if *n > 0 {
                        let tmp = v * next_n - next_sx;
                        next_sxx += tmp * tmp / (next_n * prev_n);
                        if next_sx.is_infinite() || next_sxx.is_infinite() {
                            if !sx.is_infinite() && !v.is_infinite() {
                                return Err(PgError::new(
                                    SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                                    "value out of range: overflow",
                                ));
                            }
                            next_sxx = f64::NAN;
                        }
                    } else if v.is_nan() || v.is_infinite() {
                        next_sxx = f64::NAN;
                    }
                    *n += 1;
                    *sx = next_sx;
                    *sxx = next_sxx;
                }
                _ => return Ok(false),
            },
            (Self::MinInt4 { .. }, FastAgg::MinInt4 { cur }) => match tag {
                0x00 => {}
                0x04 => {
                    let v = bits as u32 as i32;
                    if cur.is_none_or(|c| v <= c) {
                        *cur = Some(v);
                    }
                }
                _ => return Ok(false),
            },
            (Self::MaxInt4 { .. }, FastAgg::MaxInt4 { cur }) => match tag {
                0x00 => {}
                0x04 => {
                    let v = bits as u32 as i32;
                    if cur.is_none_or(|c| v >= c) {
                        *cur = Some(v);
                    }
                }
                _ => return Ok(false),
            },
            (Self::MinInt8 { .. }, FastAgg::MinInt8 { cur }) => match tag {
                0x00 => {}
                0x05 => {
                    let v = bits as i64;
                    if cur.is_none_or(|c| v <= c) {
                        *cur = Some(v);
                    }
                }
                _ => return Ok(false),
            },
            (Self::MaxInt8 { .. }, FastAgg::MaxInt8 { cur }) => match tag {
                0x00 => {}
                0x05 => {
                    let v = bits as i64;
                    if cur.is_none_or(|c| v >= c) {
                        *cur = Some(v);
                    }
                }
                _ => return Ok(false),
            },
            (Self::MinFloat8 { .. }, FastAgg::MinFloat8 { cur }) => match tag {
                0x00 => {}
                0x07 => {
                    let v = f64::from_bits(bits);
                    let replace = match *cur {
                        None => true,
                        Some(c) => {
                            if v.is_nan() {
                                c.is_nan()
                            } else {
                                c.is_nan() || v <= c
                            }
                        }
                    };
                    if replace {
                        *cur = Some(v);
                    }
                }
                _ => return Ok(false),
            },
            (Self::MaxFloat8 { .. }, FastAgg::MaxFloat8 { cur }) => match tag {
                0x00 => {}
                0x07 => {
                    let v = f64::from_bits(bits);
                    let replace = match *cur {
                        None => true,
                        Some(c) => v.is_nan() || (!c.is_nan() && v >= c),
                    };
                    if replace {
                        *cur = Some(v);
                    }
                }
                _ => return Ok(false),
            },
            _ => return Ok(false),
        }
        Ok(true)
    }

    #[inline]
    fn step(self, acc: &mut FastAgg, row: &[Datum]) -> Result<()> {
        match (self, acc) {
            (Self::CountStar, FastAgg::Count { n }) => *n += 1,
            (Self::CountCol { arg }, FastAgg::Count { n }) => {
                if arg.eval_is_non_null(row)? {
                    *n += 1;
                }
            }
            (Self::SumInt4 { arg }, FastAgg::SumInt4 { sum, has }) => {
                if let Some(v) = arg.eval_int4(row)? {
                    *sum += i128::from(v);
                    *has = true;
                }
            }
            (Self::SumInt8 { arg }, FastAgg::SumInt8 { sum, has, overflow }) => {
                if let Some(v) = arg.eval_int8(row)? {
                    *has = true;
                    if let Some(num) = overflow.as_mut() {
                        **num = arith::add(num, &Numeric::from_i64(v))?;
                    } else if let Some(s) = sum.checked_add(i128::from(v)) {
                        *sum = s;
                    } else {
                        *overflow = Some(Box::new(arith::add(&Numeric::from_i128(*sum), &Numeric::from_i64(v))?));
                    }
                }
            }
            (Self::AvgInt4 { arg }, FastAgg::AvgInt { sum, n, .. }) => {
                if let Some(v) = arg.eval_int4(row)? {
                    *sum += i128::from(v);
                    *n += 1;
                }
            }
            (Self::AvgInt8 { arg }, FastAgg::AvgInt { sum, n, overflow }) => {
                if let Some(v) = arg.eval_int8(row)? {
                    *n += 1;
                    if let Some(num) = overflow.as_mut() {
                        **num = arith::add(num, &Numeric::from_i64(v))?;
                    } else if let Some(s) = sum.checked_add(i128::from(v)) {
                        *sum = s;
                    } else {
                        *overflow = Some(Box::new(arith::add(&Numeric::from_i128(*sum), &Numeric::from_i64(v))?));
                    }
                }
            }
            (Self::SumFloat8 { arg }, FastAgg::SumFloat8 { cur }) => {
                if let Some(v) = arg.eval_float8(row)? {
                    *cur = Some(match *cur {
                        None => v,
                        Some(s) => {
                            let r = s + v;
                            if r.is_infinite() && !s.is_infinite() && !v.is_infinite() {
                                return Err(PgError::new(
                                    SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                                    "value out of range: overflow",
                                ));
                            }
                            r
                        }
                    });
                }
            }
            (Self::AvgFloat8 { arg }, FastAgg::AvgFloat8 { n, sx, sxx }) => {
                if let Some(v) = arg.eval_float8(row)? {
                    let prev_n = *n as f64;
                    let next_n = prev_n + 1.0;
                    let next_sx = *sx + v;
                    let mut next_sxx = *sxx;
                    if *n > 0 {
                        let tmp = v * next_n - next_sx;
                        next_sxx += tmp * tmp / (next_n * prev_n);
                        if next_sx.is_infinite() || next_sxx.is_infinite() {
                            if !sx.is_infinite() && !v.is_infinite() {
                                return Err(PgError::new(
                                    SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                                    "value out of range: overflow",
                                ));
                            }
                            next_sxx = f64::NAN;
                        }
                    } else if v.is_nan() || v.is_infinite() {
                        next_sxx = f64::NAN;
                    }
                    *n += 1;
                    *sx = next_sx;
                    *sxx = next_sxx;
                }
            }
            (Self::MinInt4 { arg }, FastAgg::MinInt4 { cur }) => {
                if let Some(v) = arg.eval_int4(row)? {
                    if cur.is_none_or(|c| v <= c) {
                        *cur = Some(v);
                    }
                }
            }
            (Self::MaxInt4 { arg }, FastAgg::MaxInt4 { cur }) => {
                if let Some(v) = arg.eval_int4(row)? {
                    if cur.is_none_or(|c| v >= c) {
                        *cur = Some(v);
                    }
                }
            }
            (Self::MinInt8 { arg }, FastAgg::MinInt8 { cur }) => {
                if let Some(v) = arg.eval_int8(row)? {
                    if cur.is_none_or(|c| v <= c) {
                        *cur = Some(v);
                    }
                }
            }
            (Self::MaxInt8 { arg }, FastAgg::MaxInt8 { cur }) => {
                if let Some(v) = arg.eval_int8(row)? {
                    if cur.is_none_or(|c| v >= c) {
                        *cur = Some(v);
                    }
                }
            }
            (Self::MinFloat8 { arg }, FastAgg::MinFloat8 { cur }) => {
                if let Some(v) = arg.eval_float8(row)? {
                    let replace = match *cur {
                        None => true,
                        Some(c) => {
                            if v.is_nan() {
                                c.is_nan()
                            } else {
                                c.is_nan() || v <= c
                            }
                        }
                    };
                    if replace {
                        *cur = Some(v);
                    }
                }
            }
            (Self::MaxFloat8 { arg }, FastAgg::MaxFloat8 { cur }) => {
                if let Some(v) = arg.eval_float8(row)? {
                    let replace = match *cur {
                        None => true,
                        Some(c) => v.is_nan() || (!c.is_nan() && v >= c),
                    };
                    if replace {
                        *cur = Some(v);
                    }
                }
            }
            _ => return Err(PgError::internal("mismatched fast aggregate spec and accumulator")),
        }
        Ok(())
    }
}

impl FastAgg {
    fn finalize(&self) -> Result<Datum> {
        match self {
            Self::Count { n } => Ok(Datum::Int8(*n)),
            Self::SumInt4 { sum, has } => {
                if !*has {
                    return Ok(Datum::Null);
                }
                let v = i64::try_from(*sum)
                    .map_err(|_| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))?;
                Ok(Datum::Int8(v))
            }
            Self::SumInt8 { sum, has, overflow } => {
                if !*has {
                    return Ok(Datum::Null);
                }
                match overflow {
                    Some(num) => Ok(Datum::Numeric(num.as_ref().clone())),
                    None => Ok(Datum::Numeric(Numeric::from_i128(*sum))),
                }
            }
            Self::AvgInt { sum, n, overflow } => {
                if *n == 0 {
                    return Ok(Datum::Null);
                }
                let q = match overflow {
                    Some(num) => arith::div(num, &Numeric::from_i64(*n))?,
                    None => arith::div(&Numeric::from_i128(*sum), &Numeric::from_i64(*n))?,
                };
                Ok(Datum::Numeric(q))
            }
            Self::SumFloat8 { cur } => Ok(cur.map_or(Datum::Null, Datum::Float8)),
            Self::AvgFloat8 { n, sx, .. } => {
                if *n == 0 {
                    Ok(Datum::Null)
                } else {
                    Ok(Datum::Float8(*sx / *n as f64))
                }
            }
            Self::MinInt4 { cur } | Self::MaxInt4 { cur } => Ok(cur.map_or(Datum::Null, Datum::Int4)),
            Self::MinInt8 { cur } | Self::MaxInt8 { cur } => Ok(cur.map_or(Datum::Null, Datum::Int8)),
            Self::MinFloat8 { cur } | Self::MaxFloat8 { cur } => Ok(cur.map_or(Datum::Null, Datum::Float8)),
        }
    }
}

struct FastIntHashSpec {
    key_col: usize,
    key_ty_oid: Oid,
    aggs: Vec<FastAggSpec>,
}

#[derive(Default)]
struct FastIntHashState {
    map: HashMap<i64, usize, FastIntBuildHasher>,
    null_group: Option<usize>,
    keys: Vec<Option<i64>>,
    /// Flat accumulator storage: group `gi` owns `accs[gi * naggs .. (gi + 1) * naggs]`.
    accs: Vec<FastAgg>,
    active: bool,
}

impl FastIntHashState {
    fn clear(&mut self) {
        self.map.clear();
        self.null_group = None;
        self.keys.clear();
        self.accs.clear();
        self.active = false;
    }
}

fn int_key_to_datum(oid: Oid, v: Option<i64>) -> Datum {
    match (oid, v) {
        (_, None) => Datum::Null,
        (oids::INT2, Some(k)) => Datum::Int2(k as i16),
        (oids::INT4, Some(k)) => Datum::Int4(k as i32),
        (_, Some(k)) => Datum::Int8(k),
    }
}

fn extract_int_key_datum(row: &[Datum], col: usize) -> Result<Option<i64>> {
    match row.get(col) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::Int2(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int4(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int8(v)) => Ok(Some(*v)),
        Some(other) => Err(PgError::internal(format!("expected integer group key, got {other:?}"))),
    }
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
            if matches!(key_ty_oid, oids::INT2 | oids::INT4 | oids::INT8) {
                if let ExprKind::InputRef(slot) = n.group_keys[0].kind {
                    return Some(FastIntHashSpec { key_col: slot as usize, key_ty_oid, aggs });
                }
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

/// The builtin aggregate that runs user aggregate `agg`, when the two share an `internal` state and
/// the same builtin support functions. Only the builtin's own state can hold an `internal` value.
fn builtin_equivalent(cx: &ExecContext, agg: Oid) -> Result<Option<Oid>> {
    let snap = cx.se.env.snapshot();
    let (Some(def), Some(function)) = (snap.aggregate_def(agg), snap.function(agg)) else { return Ok(None) };
    if def.transtype != oids::INTERNAL {
        return Ok(None);
    }
    let (Some(transfn), Some(finalfn)) = (builtin_proc(def.transfn), builtin_proc(def.finalfn)) else {
        return Ok(None);
    };
    let found = AGGREGATES.iter().find(|a| {
        a.transtype == oids::INTERNAL
            && a.transfn == transfn.name
            && a.finalfn == finalfn.name
            && (a.kind == AggKind::Normal) == (def.kind == b'n')
    });
    let Some(found) = found else { return Ok(None) };
    crate::perm::require_function_privilege(&cx.se, function)?;
    Ok(Some(found.oid))
}

impl AggCallRt {
    /// Whether a sort key of this call has an operator of its own (`ORDER BY x USING <op>`).
    fn sorts_by_operator(&self) -> bool {
        self.sort_keys.iter().any(|k| k.using_op.is_some())
    }
}

/// The rows of a sorted DISTINCT aggregate without the repeats: a row repeats the one before it when every
/// sort key compares equal and the arguments are equal under the DISTINCT columns (PG `process_ordered_aggregate_multi`
/// compares the sorted rows with the equality operator of each sort key).
fn drop_repeats(ex: &mut Executor, c: &AggCallRt, sorted: Vec<(Vec<Datum>, Vec<Datum>)>) -> Result<Vec<(Vec<Datum>, Vec<Datum>)>> {
    let mut kept: Vec<(Vec<Datum>, Vec<Datum>)> = Vec::with_capacity(sorted.len());
    for item in sorted {
        let repeat = match kept.last() {
            Some(prev) => {
                crate::sortutil::compare_keys(ex, &c.sort_keys, &prev.0, &item.0)? == std::cmp::Ordering::Equal
                    && match (
                        try_encode_hash_key_vec(&ex.se().env, &c.distinct_cols, &prev.1)?,
                        try_encode_hash_key_vec(&ex.se().env, &c.distinct_cols, &item.1)?,
                    ) {
                        (Some(a), Some(b)) => a == b,
                        _ => record_keys_match(&ex.se().env, &c.distinct_cols, &prev.1, &item.1)?,
                    }
            }
            None => false,
        };
        if !repeat {
            kept.push(item);
        }
    }
    Ok(kept)
}

/// Whether `n.input` already delivers rows ordered by `n.group_keys` (when `Sorted`) followed by
/// `sort_keys` as a prefix of an explicit `Sort` node's keys.
fn input_presorted_by(n: &AggregateNode, sort_keys: &[SortKeyRt]) -> bool {
    if n.split != AggSplit::Simple || n.grouping_sets.is_some() || matches!(n.strategy, AggStrategy::Hashed) {
        return false;
    }
    let NodeKind::Sort(sort) = &n.input.kind else {
        return false;
    };
    let prefix = n.group_keys.len();
    if prefix > 0 {
        if !matches!(n.strategy, AggStrategy::Sorted) || sort.keys.len() < prefix {
            return false;
        }
        if !n.group_keys.iter().zip(&sort.keys[..prefix]).all(|(g, s)| {
            s.expr == *g && s.using_op.is_none() && s.expr.collation == g.collation
        }) {
            return false;
        }
    }
    let Some(rest) = sort.keys.get(prefix..) else {
        return false;
    };
    if rest.len() < sort_keys.len() {
        return false;
    }
    sort_keys.iter().zip(rest).all(|(want, have)| {
        want.using_op.is_none()
            && have.using_op.is_none()
            && want.expr == have.expr
            && want.descending == have.descending
            && want.nulls_first == have.nulls_first
            && want.collation == have.expr.collation
    })
}

/// Static information of one aggregate call.
fn build_call(c: &AggCall) -> AggCallRt {
    let mut order_exprs: Vec<KeySource> = c
        .order_by
        .iter()
        .map(|k| match c.args.iter().position(|a| c.distinct && *a == k.expr) {
            Some(i) => KeySource::Arg(i),
            None => KeySource::Expr(k.expr.clone()),
        })
        .collect();
    let mut sort_keys: Vec<SortKeyRt> = c.order_by.iter().map(SortKeyRt::from_spec).collect();
    if c.distinct && order_sensitive(c.agg, &c.arg_types) {
        // Built exactly as `ORDER BY` keys are. Collation 0: v1 sorts by code point whatever the
        // collation (see `SortKeySpec::collation`), and `ORDER BY` keys carry none either.
        for (i, a) in c.args.iter().enumerate() {
            order_exprs.push(KeySource::Arg(i));
            sort_keys.push(SortKeyRt::from_spec(&SortKeySpec {
                expr: a.clone(),
                descending: false,
                nulls_first: false,
                collation: 0,
                using_op: None,
            }));
        }
    }
    AggCallRt {
        call: c.clone(),
        catalog: None,
        order_exprs,
        sort_keys,
        // An ordered-set aggregate takes its values from the sort. A hypothetical-set one compares each column
        // under its own collation (`SortOrder::collation`).
        collation: match builtin_aggregate(c.agg).map(|a| a.kind) {
            Some(AggKind::Hypothetical) => 0,
            _ => c.args.iter().chain(c.order_by.iter().map(|o| &o.expr)).map(|e| e.collation).find(|c| *c != 0).unwrap_or(0),
        },
        distinct_cols: c.args.iter().map(|a| KeyColumn::asc(a.ty).collated(a.collation)).collect(),
        has_record_distinct: false,
        share_from: None,
    }
}

/// PG `find_compatible_aggref`: two catalog aggregate calls over the same input, with the same filter,
/// DISTINCT and ORDER BY, and the same transition function, state type and initial value, keep one
/// transition state between them.
fn shares_transition(cx: &ExecContext, a: &AggCallRt, b: &AggCallRt) -> bool {
    let (Some(ca), Some(cb)) = (&a.catalog, &b.catalog) else {
        return false;
    };
    if ca.ordered_set || cb.ordered_set || ca.inverse.is_some() || cb.inverse.is_some() {
        return false;
    }
    let (x, y) = (&a.call, &b.call);
    if !x.direct_args.is_empty() || !y.direct_args.is_empty() || a.collation != b.collation {
        return false;
    }
    if x.args != y.args
        || x.filter != y.filter
        || x.star != y.star
        || x.arg_types != y.arg_types
        || x.distinct != y.distinct
        || x.order_by != y.order_by
    {
        return false;
    }
    // A volatile input is evaluated for each aggregate that names it (PG `find_compatible_agg`).
    let inputs = x.args.iter().chain(&x.filter).chain(x.order_by.iter().map(|k| &k.expr));
    if inputs.into_iter().any(pgarbor_plan::pushdown::is_volatile) {
        return false;
    }
    if ca.transition.oid != cb.transition.oid || ca.state_type != cb.state_type {
        return false;
    }
    let snap = cx.se.env.snapshot();
    match (snap.aggregate_def(x.agg), snap.aggregate_def(y.agg)) {
        (Some(p), Some(q)) => p.initval == q.initval,
        _ => false,
    }
}

/// A grouping set over `members` (indexes into `keys`). Mask bit k is set when key k is NOT a member.
fn make_set(members: &[usize], keys: &[BoundExpr]) -> Result<SetDef> {
    let mut key_cols = Vec::with_capacity(members.len());
    for &k in members {
        let key = keys.get(k).ok_or_else(|| {
            PgError::internal(format!("grouping set refers to group key {k} of {}", keys.len()))
        })?;
        key_cols.push(KeyColumn::asc(key.ty).collated(key.collation));
    }
    let mut mask: u64 = 0;
    for k in 0..keys.len().min(MAX_MASK_KEYS) {
        if !members.contains(&k) {
            mask |= 1u64 << k;
        }
    }
    let column = |k: &BoundExpr| match k.kind {
        pgarbor_sql::ir::ExprKind::InputRef(slot) => Some(slot as usize),
        _ => None,
    };
    let kept: Vec<usize> = members.iter().filter_map(|&k| keys.get(k).and_then(column)).collect();
    let nulled = keys.iter().filter_map(column).filter(|slot| !kept.contains(slot)).collect();
    Ok(SetDef { members: members.to_vec(), key_cols, hash_procs: None, mask: mask as i64, nulled })
}

/// Fresh states for every aggregate call of a new group. Direct arguments are evaluated only at
/// finalization, over `row`, the group's first input row (`&[]` for the empty set without input).
fn new_instances(ex: &mut Executor, calls: &[AggCallRt], row: &[Datum]) -> Result<Vec<AggInstance>> {
    let mut out = Vec::with_capacity(calls.len());
    for c in calls {
        let state = if let Some(catalog) = &c.catalog {
            GroupState::Catalog { value: catalog.initial.clone(), no_transition_value: catalog.initial.is_null() }
        } else if c.call.direct_args.is_empty() {
            builtin_state(ex, c, Vec::new())?
        } else {
            GroupState::Deferred
        };
        let direct_row = if c.call.direct_args.is_empty() { Vec::new() } else { row.to_vec() };
        let seen_rows = c.has_record_distinct.then(Vec::new);
        out.push(AggInstance { state, seen: HashSet::new(), seen_rows, has_unkeyed_seen: false, buf: Vec::new(), direct_row });
    }
    Ok(out)
}

fn builtin_state(ex: &mut Executor, c: &AggCallRt, direct_args: Vec<Datum>) -> Result<GroupState> {
    let spec = AggSpec {
        agg_oid: c.call.agg,
        arg_types: c.call.arg_types.clone(),
        result_type: c.call.result_type,
        direct_args,
        sort_orders: c
            .call
            .order_by
            .iter()
            .map(|k| SortOrder { descending: k.descending, nulls_first: k.nulls_first, collation: k.expr.collation })
            .collect(),
    };
    Ok(GroupState::Builtin(with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| {
        make_aggregate(&spec, fc)
    })?))
}

/// The transition value of an aggregate call.
fn state_value(ex: &Executor, c: &AggCallRt, inst: &AggInstance) -> Result<Datum> {
    match &inst.state {
        GroupState::Builtin(state) => {
            with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| state.finalize(fc))
        }
        GroupState::Catalog { value, .. } => Ok(value.clone()),
        // Built at finalization: there is no state while rows are read.
        GroupState::Deferred => Ok(Datum::Null),
    }
}

/// Whether the value of `expr` comes as it is out of a row that is stored: in a table, in a sort or in a hash table.
fn is_stored(input: &PlanNode, expr: &BoundExpr) -> bool {
    let pgarbor_sql::ir::ExprKind::InputRef(slot) = &expr.kind else { return false };
    match &input.kind {
        NodeKind::SeqScan(_)
        | NodeKind::IndexScan(_)
        | NodeKind::BitmapHeapScan(_)
        | NodeKind::Sort(_)
        | NodeKind::Materialize(_)
        | NodeKind::Memoize(_)
        | NodeKind::CteScan(_) => true,
        NodeKind::Project(n) => n.exprs.get(*slot as usize).is_some_and(|e| is_stored(&n.input, e)),
        NodeKind::Filter(n) => is_stored(&n.input, expr),
        NodeKind::BindCtes(n) => is_stored(&n.input, expr),
        NodeKind::Limit(n) => is_stored(&n.input, expr),
        // The inner rows are those of the hash table.
        NodeKind::HashJoin(n) => (*slot as usize) >= n.outer.out.len() || is_stored(&n.outer, expr),
        _ => false,
    }
}

/// Feed one input row to every aggregate call of a group (FILTER, DISTINCT and ORDER BY handling). `memory`: where its
/// memory is followed, with the table and group there.
fn feed_row(
    ex: &mut Executor,
    calls: &[AggCallRt],
    insts: &mut [AggInstance],
    row: &[Datum],
    mut memory: Option<(&mut HashMemory, usize, usize)>,
) -> Result<()> {
    for (i, (c, inst)) in calls.iter().zip(insts.iter_mut()).enumerate() {
        if c.share_from.is_some() {
            continue;
        }
        if let Some(filter) = &c.call.filter {
            if !eval_qual(ex, filter, row)? {
                continue;
            }
        }
        let mut args: Vec<Datum> = if c.call.star { Vec::new() } else { eval_exprs(ex, &c.call.args, row)? };
        if c.call.result_type.oid == oids::RECORD {
            crate::record_check::name_record_inputs(ex.cx, &c.call.args, &mut args)?;
        }
        // A sort key with its own operator can tell apart values that `=` does not (`USING *<` against `<`), so
        // the repeats of such a call are found after the sort (`drop_repeats`), not as the rows come.
        if c.call.distinct && !c.sorts_by_operator() {
            if !insert_distinct(&ex.se().env, c, inst, &args)? {
                continue;
            }
        }
        if c.sort_keys.is_empty() {
            inst.transition(ex, c, &args)?;
            if let Some((memory, table, group)) = &mut memory {
                memory.transition(ex.cx, (*table, *group, i), &args, || state_value(ex, c, inst));
            }
        } else {
            let mut keyvals = Vec::with_capacity(c.order_exprs.len());
            for source in &c.order_exprs {
                keyvals.push(match source {
                    KeySource::Arg(i) => args[*i].clone(),
                    KeySource::Expr(e) => eval(ex, e, row)?,
                });
            }
            inst.buf.push((keyvals, args));
        }
    }
    Ok(())
}

/// Finalize one aggregate call of a group: sort and feed the buffered rows when it has sort keys,
/// then produce the result.
fn finish_instance(ex: &mut Executor, c: &AggCallRt, inst: &mut AggInstance) -> Result<Datum> {
    if matches!(inst.state, GroupState::Deferred) {
        let direct = eval_exprs(ex, &c.call.direct_args, &inst.direct_row)?;
        inst.state = builtin_state(ex, c, direct)?;
    }
    if !c.sort_keys.is_empty() {
        let items = std::mem::take(&mut inst.buf);
        let mut sorted = items;
        sort_pairs(ex, &c.sort_keys, &mut sorted)?;
        if c.call.distinct && c.sorts_by_operator() {
            sorted = drop_repeats(ex, c, sorted)?;
        }
        for (_, args) in sorted.iter() {
            inst.transition(ex, c, args)?;
        }
    }
    match &inst.state {
        GroupState::Builtin(state) => {
            with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| state.finalize(fc))
        }
        GroupState::Catalog { value, .. } => {
            let catalog = c.catalog.as_ref().ok_or_else(|| PgError::internal("missing aggregate definition"))?;
            let direct = eval_exprs(ex, &c.call.direct_args, &inst.direct_row)?;
            catalog.finish(ex, value, &direct)
        }
        GroupState::Deferred => Err(PgError::internal("aggregate state was not built"))
    }
}

/// Output row of a finished group (module docs) when it passes HAVING.
fn emit_group(
    ex: &mut Executor,
    calls: &[AggCallRt],
    set: &SetDef,
    grouping: bool,
    group: &mut Group,
    having: &Option<BoundExpr>,
) -> Result<Option<Row>> {
    let mut out: Row = Vec::with_capacity(group.keys.len() + calls.len() + 1);
    out.extend(group.keys.iter().cloned());
    for (i, c) in calls.iter().enumerate() {
        if let Some(j) = c.share_from {
            // The source call precedes this one, so it is already finished: copy its transition value.
            let shared = match &group.insts[j].state {
                GroupState::Catalog { value, no_transition_value } => {
                    GroupState::Catalog { value: value.clone(), no_transition_value: *no_transition_value }
                }
                _ => return Err(PgError::internal("a shared aggregate transition state is not a catalog state")),
            };
            group.insts[i].state = shared;
        }
        for &slot in &set.nulled {
            if let Some(value) = group.insts[i].direct_row.get_mut(slot) {
                *value = Datum::Null;
            }
        }
        let value = finish_instance(ex, c, &mut group.insts[i])?;
        out.push(value);
    }
    if grouping {
        out.push(Datum::Int8(set.mask));
    }
    if eval_opt_qual(ex, having, &out)? {
        Ok(Some(out))
    } else {
        Ok(None)
    }
}

/// Record `args` in `inst`'s DISTINCT set. Returns `true` if `args` was not seen before.
/// When a `record` column carries differing anonymous shapes, compares pairwise via
/// `compare::not_distinct` so PG 18.7 `42804` fires iff shared columns agree (`rowtypes.c:1036`).
fn insert_distinct(
    env: &dyn pgarbor_types::TypeEnv,
    c: &AggCallRt,
    inst: &mut AggInstance,
    args: &[Datum],
) -> Result<bool> {
    let key = try_encode_hash_key_vec(env, &c.distinct_cols, args)?;
    match key {
        Some(bytes) => {
            if inst.has_unkeyed_seen {
                if let Some(rows) = &inst.seen_rows {
                    for prev in rows {
                        if record_keys_match(env, &c.distinct_cols, prev, args)? {
                            return Ok(false);
                        }
                    }
                }
            }
            if !inst.seen.insert(bytes) {
                return Ok(false);
            }
            if let Some(rows) = &mut inst.seen_rows {
                rows.push(args.to_vec());
            }
            Ok(true)
        }
        None => {
            let rows = inst.seen_rows.get_or_insert_with(Vec::new);
            for prev in rows.iter() {
                if record_keys_match(env, &c.distinct_cols, prev, args)? {
                    return Ok(false);
                }
            }
            inst.has_unkeyed_seen = true;
            rows.push(args.to_vec());
            Ok(true)
        }
    }
}

/// Look up `member_vals` in `table`, falling back to pairwise `compare::not_distinct` when
/// anonymous `record` shapes differ (`rowtypes.c:1036`).
fn lookup_group(
    env: &dyn pgarbor_types::TypeEnv,
    set: &SetDef,
    table: &SetTable,
    member_vals: &[Datum],
) -> Result<(Option<usize>, Option<Vec<u8>>)> {
    let key = try_encode_hash_key_vec(env, &set.key_cols, member_vals)?;
    match key {
        Some(bytes) => {
            for &gi in &table.unkeyed {
                let existing: Vec<Datum> = set.members.iter().map(|&k| table.groups[gi].keys[k].clone()).collect();
                if record_keys_match(env, &set.key_cols, &existing, member_vals)? {
                    return Ok((Some(gi), Some(bytes)));
                }
            }
            Ok((table.index.get(&bytes).copied(), Some(bytes)))
        }
        None => {
            for (gi, group) in table.groups.iter().enumerate() {
                let existing: Vec<Datum> = set.members.iter().map(|&k| group.keys[k].clone()).collect();
                if record_keys_match(env, &set.key_cols, &existing, member_vals)? {
                    return Ok((Some(gi), None));
                }
            }
            Ok((None, None))
        }
    }
}

/// Find the group of `kv`'s member keys in `table`, creating it (from `row`) when absent.
fn find_or_create(
    ex: &mut Executor,
    calls: &[AggCallRt],
    set: &SetDef,
    table: &mut SetTable,
    kv: &[Datum],
    row: &[Datum],
) -> Result<usize> {
    let member_vals: Vec<Datum> = set.members.iter().map(|&k| kv[k].clone()).collect();
    let (found, bytes) = lookup_group(&ex.se().env, set, table, &member_vals)?;
    if let Some(gi) = found {
        return Ok(gi);
    }
    let mut keys = vec![Datum::Null; kv.len()];
    for &k in &set.members {
        keys[k] = kv[k].clone();
    }
    let insts = new_instances(ex, calls, row)?;
    table.groups.push(Group { place: 0, keys, insts });
    let gi = table.groups.len() - 1;
    match bytes {
        Some(bytes) => {
            table.index.insert(bytes, gi);
        }
        None => table.unkeyed.push(gi),
    }
    Ok(gi)
}

/// `IS NOT DISTINCT FROM` over key columns when comparing anonymous records with differing shapes:
/// uses `TypeId::RECORD` for `record` columns so `compare::record_cmp` compares shared columns by
/// runtime type and raises PG 18.7 `42804` iff shared columns agree (`rowtypes.c:1036`).
fn record_keys_match(env: &dyn pgarbor_types::TypeEnv, cols: &[KeyColumn], a: &[Datum], b: &[Datum]) -> Result<bool> {
    for ((col, x), y) in cols.iter().zip(a.iter()).zip(b.iter()) {
        let base = pgarbor_types::registry::base_type(env, col.ty.oid);
        let ty = match base {
            oids::RECORD => TypeId::RECORD,
            oids::RECORD_ARRAY => TypeId::of(oids::RECORD_ARRAY),
            _ => col.ty,
        };
        if !with_collation(env, col.collation, |env| compare::not_distinct(env, ty, x, y))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `IS NOT DISTINCT FROM` over all group keys (streaming mode group boundaries).
fn keys_match(ex: &Executor, types: &[(TypeId, Oid)], a: &[Datum], b: &[Datum]) -> Result<bool> {
    for (((ty, collation), x), y) in types.iter().zip(a.iter()).zip(b.iter()) {
        if !with_collation(&ex.se().env, *collation, |env| compare::not_distinct(env, *ty, x, y))? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl AggregateOp {
    /// Hashed mode: consume the whole input into one hash table per grouping set.
    /// The final step: put together the states the participants ended up with.
    fn combine(&mut self, ex: &mut Executor) -> Result<()> {
        let parts = self.input.take_partial(ex)?.ok_or_else(|| PgError::internal("no partial aggregation below"))?;
        let mut groups: Vec<Group> = parts.into_iter().flat_map(|p| p.0).collect();
        groups.sort_by_key(|g| g.place);
        let (Some(set), Some(table)) = (self.sets.first(), self.tables.first_mut()) else { return Ok(()) };
        for group in groups {
            ex.tick(&mut self.ticks)?;
            let member_vals: Vec<Datum> = set.members.iter().map(|&k| group.keys[k].clone()).collect();
            let (found, bytes) = lookup_group(&ex.se().env, set, table, &member_vals)?;
            match found {
                None => {
                    let gi = table.groups.len();
                    match bytes {
                        Some(bytes) => {
                            table.index.insert(bytes, gi);
                        }
                        None => table.unkeyed.push(gi),
                    }
                    table.groups.push(group);
                }
                Some(at) => {
                    for ((c, into), from) in self.calls.iter().zip(&mut table.groups[at].insts).zip(group.insts) {
                        match (&mut into.state, &from.state) {
                            (GroupState::Builtin(a), GroupState::Builtin(b)) => {
                                let partial = b.partial().ok_or_else(|| PgError::internal("this aggregate state cannot be combined"))?;
                                with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| a.combine(partial, fc))?;
                            }
                            (
                                GroupState::Catalog { value: dst, no_transition_value: dst_empty },
                                GroupState::Catalog { value: src, no_transition_value: src_empty },
                            ) => {
                                let catalog = c.catalog.as_ref().ok_or_else(|| PgError::internal("missing aggregate definition"))?;
                                let combine = catalog.combine_fn.as_ref().ok_or_else(|| PgError::internal("this aggregate state cannot be combined"))?;
                                if combine.strict {
                                    if src.is_null() {
                                        continue;
                                    }
                                    if *dst_empty {
                                        *dst = src.clone();
                                        *dst_empty = *src_empty;
                                        continue;
                                    }
                                    if dst.is_null() {
                                        continue;
                                    }
                                }
                                *dst = combine.call(ex, vec![dst.clone(), src.clone()], &catalog.combine_types, catalog.state_type, catalog.collation)?;
                                *dst_empty = false;
                            }
                            _ => return Err(PgError::internal("combining unlike aggregate states")),
                        }
                    }
                }
            }
        }
        if !self.merge.is_empty() {
            let keys: Vec<SortKeyRt> = self.merge.iter().map(|(_, k)| k.clone()).collect();
            let mut order: Vec<(Vec<Datum>, Group)> = std::mem::take(&mut table.groups)
                .into_iter()
                .map(|g| (self.merge.iter().map(|(at, _)| g.keys[*at].clone()).collect(), g))
                .collect();
            crate::sortutil::sort_pairs(ex, &keys, &mut order)?;
            table.groups = order.into_iter().map(|(_, g)| g).collect();
        }
        Ok(())
    }

    /// Summary of spilled hash aggregation batches and temporary disk usage.
    #[cfg(test)]
    pub(crate) fn spill_stats(&self) -> HashSpillStats {
        self.spill_stats
    }

    fn total_hashed_groups(&self) -> usize {
        self.sets
            .iter()
            .zip(&self.tables)
            .filter(|(s, _)| !s.members.is_empty())
            .map(|(_, t)| t.groups.len())
            .sum()
    }

    /// Track a newly created group in `self.memory` (when EXPLAIN ANALYZE stats are collected).
    fn track_new_group(&mut self, cx: &ExecContext, hashed_idx: usize, set_idx: usize, group_keys: &[Datum]) {
        if self.memory.is_some() {
            let members = &self.sets[set_idx].members;
            let types: Vec<TypeId> = members.iter().map(|m| self.key_types[*m].0).collect();
            let keys: Vec<Datum> = members.iter().map(|m| group_keys[*m].clone()).collect();
            let sized = self.memory.as_mut().and_then(|m| m.add_group(cx, hashed_idx, &types, &keys));
            if sized.is_none() {
                self.memory = None;
            }
        }
    }

    /// PG `agg_fill_hash_table`: consume the input into per-set hash tables, spilling new groups to
    /// partitioned temporary batch files when memory exceeds `hash_mem_limit`.
    fn consume(&mut self, ex: &mut Executor) -> Result<()> {
        self.spill_disk.configure_from_context(ex.cx);
        if self.split == AggSplit::Final {
            self.combine(ex)?;
        }
        let allow_spill = self.split == AggSplit::Simple
            && cfg!(not(target_arch = "wasm32"))
            && self.sets.iter().all(|s| !has_record_key(&ex.se().env, &s.key_cols));
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, 0, hash_mem_limit).0;
        let mut mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let mut est_bytes: usize = 0;
        let mut peak_mem: usize = 0;
        let mut spill_mode = false;
        let mut spills: Vec<Option<HashAggSpill>> = (0..self.sets.len()).map(|_| None).collect();

        loop {
            let next = if self.split == AggSplit::Final { None } else { self.input.next(ex)? };
            let Some(row) = next else { break };
            ex.tick(&mut self.ticks)?;
            let kv = eval_exprs(ex, &self.keys, &row)?;
            let mut hashed = 0;
            for si in 0..self.sets.len() {
                if self.sets[si].members.is_empty() {
                    let gi = find_or_create(ex, &self.calls, &self.sets[si], &mut self.tables[si], &kv, &row)?;
                    feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, None)?;
                    continue;
                }
                let member_vals: Vec<Datum> = self.sets[si].members.iter().map(|&k| kv[k].clone()).collect();
                let (found, key_bytes) = lookup_group(&ex.se().env, &self.sets[si], &self.tables[si], &member_vals)?;
                if let Some(gi) = found {
                    let memory = self.memory.as_mut().map(|m| (m, hashed, gi));
                    feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
                    hashed += 1;
                    continue;
                }
                // PG `hash_agg_check_limits` + `hash_agg_enter_spill_mode`: only spill once at least
                // one group resides in memory so every pass is guaranteed to make progress.
                if allow_spill && !spill_mode && self.total_hashed_groups() > 0 && est_bytes > mem_limit {
                    spill_mode = true;
                    let mut new_limit = mem_limit;
                    for sj in 0..self.sets.len() {
                        if !self.sets[sj].members.is_empty() {
                            let est_groups = (self.tables[sj].groups.len().max(64)) as f64;
                            let entry_size = if self.tables[sj].groups.is_empty() {
                                DEFAULT_HASH_ENTRY_SIZE
                            } else {
                                (est_bytes as f64 / self.total_hashed_groups().max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE)
                            };
                            let (spill, lim) = HashAggSpill::init(0, est_groups, entry_size, hash_mem_limit);
                            spills[sj] = Some(spill);
                            new_limit = lim;
                        }
                    }
                    mem_limit = new_limit;
                }
                if spill_mode {
                    if let (Some(spill), Some(bytes)) = (spills[si].as_mut(), key_bytes.as_deref()) {
                        let hash = hash_bytes_u32(bytes);
                        spill.spill_tuple(&self.spill_disk, hash, &row)?;
                    }
                    hashed += 1;
                    continue;
                }
                // Insert new group in memory.
                let mut keys = vec![Datum::Null; kv.len()];
                for &k in &self.sets[si].members {
                    keys[k] = kv[k].clone();
                }
                let insts = new_instances(ex, &self.calls, &row)?;
                let place = self.place.as_ref().map_or(0, |p| p.load(std::sync::atomic::Ordering::Relaxed));
                let gi = self.tables[si].groups.len();
                self.tables[si].groups.push(Group { place, keys, insts });
                match key_bytes {
                    Some(bytes) => {
                        self.tables[si].index.insert(bytes, gi);
                        if self.tables[si].slot_order.is_some()
                            && let Some(procs) = self.sets[si].hash_procs.as_deref()
                        {
                            match tuple_hash(ex, &self.sets[si].key_cols, procs, &member_vals) {
                                Ok(h) => {
                                    if let Some(order) = self.tables[si].slot_order.as_mut() {
                                        order.insert(h, gi);
                                    }
                                }
                                Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => {
                                    self.tables[si].slot_order = None;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    None => self.tables[si].unkeyed.push(gi),
                }
                est_bytes = est_bytes.saturating_add(estimate_group_bytes(&member_vals, self.calls.len()));
                peak_mem = peak_mem.max(est_bytes);
                let group_keys = self.tables[si].groups[gi].keys.clone();
                self.track_new_group(ex.cx, hashed, si, &group_keys);
                let memory = self.memory.as_mut().map(|m| (m, hashed, gi));
                feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
                hashed += 1;
            }
        }
        // PG `hashagg_finish_initial_spills`.
        if spill_mode {
            self.spill_stats.spilled = true;
            for (si, spill) in spills.into_iter().enumerate() {
                if let Some(s) = spill {
                    s.finish(si, &mut self.spill_batches, &mut self.spill_stats)?;
                }
            }
        }
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(peak_mem);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        // An empty grouping set always yields its one group, even for empty input.
        let nulls = vec![Datum::Null; self.keys.len()];
        let empty: Row = Vec::new();
        for si in 0..self.sets.len() {
            if self.sets[si].members.is_empty() && self.tables[si].groups.is_empty() {
                find_or_create(ex, &self.calls, &self.sets[si], &mut self.tables[si], &nulls, &empty)?;
            }
        }
        Ok(())
    }

    /// PG `agg_refill_hash_table`: pop the next spilled batch and refill its hash table,
    /// recursively spilling to finer hash-bit partitions if it still exceeds `hash_mem_limit`.
    fn refill_hash_table(&mut self, ex: &mut Executor) -> Result<bool> {
        let Some(mut batch) = self.spill_batches.pop() else {
            return Ok(false);
        };
        for table in &mut self.tables {
            table.index.clear();
            table.unkeyed.clear();
            table.groups.clear();
            if let Some(order) = table.slot_order.as_mut() {
                order.clear();
            }
            table.emit_order = None;
        }
        if let Some(m) = self.memory.as_mut() {
            m.clear();
        }
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, batch.used_bits, hash_mem_limit).0;
        let mut mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let mut est_bytes: usize = 0;
        let mut peak_mem: usize = 0;
        let mut spill_mode = false;
        let mut child_spill: Option<HashAggSpill> = None;
        let can_split = batch.used_bits < 32;
        let si = batch.setno;
        let hashed_idx = self.sets[..si].iter().filter(|s| !s.members.is_empty()).count();

        while let Some((hash, row)) = batch.reader.next()? {
            ex.tick(&mut self.ticks)?;
            let kv = eval_exprs(ex, &self.keys, &row)?;
            let member_vals: Vec<Datum> = self.sets[si].members.iter().map(|&k| kv[k].clone()).collect();
            let (found, key_bytes) = lookup_group(&ex.se().env, &self.sets[si], &self.tables[si], &member_vals)?;
            if let Some(gi) = found {
                let memory = self.memory.as_mut().map(|m| (m, hashed_idx, gi));
                feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
                continue;
            }
            if !spill_mode && can_split && !self.tables[si].groups.is_empty() && est_bytes > mem_limit {
                spill_mode = true;
                let entry_size = (est_bytes as f64 / self.tables[si].groups.len().max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE);
                let (s, new_limit) = HashAggSpill::init(
                    batch.used_bits,
                    self.tables[si].groups.len() as f64,
                    entry_size,
                    hash_mem_limit,
                );
                child_spill = Some(s);
                mem_limit = new_limit;
            }
            if spill_mode {
                if let Some(s) = child_spill.as_mut() {
                    s.spill_tuple(&self.spill_disk, hash, &row)?;
                }
                continue;
            }
            let mut keys = vec![Datum::Null; kv.len()];
            for &k in &self.sets[si].members {
                keys[k] = kv[k].clone();
            }
            let insts = new_instances(ex, &self.calls, &row)?;
            let gi = self.tables[si].groups.len();
            self.tables[si].groups.push(Group { place: 0, keys, insts });
            match key_bytes {
                Some(bytes) => {
                    self.tables[si].index.insert(bytes, gi);
                    if self.tables[si].slot_order.is_some()
                        && let Some(procs) = self.sets[si].hash_procs.as_deref()
                    {
                        match tuple_hash(ex, &self.sets[si].key_cols, procs, &member_vals) {
                            Ok(h) => {
                                if let Some(order) = self.tables[si].slot_order.as_mut() {
                                    order.insert(h, gi);
                                }
                            }
                            Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => {
                                self.tables[si].slot_order = None;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                None => self.tables[si].unkeyed.push(gi),
            }
            est_bytes = est_bytes.saturating_add(estimate_group_bytes(&member_vals, self.calls.len()));
            peak_mem = peak_mem.max(est_bytes);
            let group_keys = self.tables[si].groups[gi].keys.clone();
            self.track_new_group(ex.cx, hashed_idx, si, &group_keys);
            let memory = self.memory.as_mut().map(|m| (m, hashed_idx, gi));
            feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
        }
        // Explicitly drop the finished batch reader to reclaim its temp file before processing children.
        drop(batch.reader);
        if let Some(s) = child_spill {
            s.finish(si, &mut self.spill_batches, &mut self.spill_stats)?;
        }
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(peak_mem);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        self.emit_set = si;
        self.emit_idx = 0;
        Ok(true)
    }

    /// Fast path for keyless scalar aggregates (`count(*)`, `count(col)`, `sum`/`avg`/`min`/`max`
    /// on `int4`/`int8`/`float8`).
    fn consume_fast_plain(&mut self, ex: &mut Executor) -> Result<()> {
        let Some(specs) = self.fast_plain.as_deref() else { return Ok(()) };
        let mut accs: Vec<FastAgg> = specs.iter().copied().map(FastAggSpec::init).collect();
        let (mut consumed, mut finished) = (0u64, false);
        if let Ok(single_col) = FastAggSpec::single_col_of_specs(specs) {
            let folded = match (specs, accs.as_mut_slice()) {
                ([FastAggSpec::CountStar], [FastAgg::Count { n }]) => {
                    self.input.fold_plain_scalar(ex, None, &mut |_tag, _bits| {
                        *n += 1;
                        Ok(true)
                    })?
                }
                ([FastAggSpec::CountStar, FastAggSpec::SumInt4 { .. }], [FastAgg::Count { n }, FastAgg::SumInt4 { sum, has }]) => {
                    self.input.fold_plain_scalar(ex, single_col, &mut |tag, bits| {
                        match tag {
                            0x00 => {
                                *n += 1;
                                Ok(true)
                            }
                            0x04 => {
                                *n += 1;
                                *sum += i128::from(bits as u32 as i32);
                                *has = true;
                                Ok(true)
                            }
                            _ => Ok(false),
                        }
                    })?
                }
                _ => self.input.fold_plain_scalar(ex, single_col, &mut |tag, bits| {
                    // Validate every spec before mutating any accumulator on mismatch.
                    let all_ok = specs.iter().all(|s| match (*s, tag) {
                        (FastAggSpec::CountStar | FastAggSpec::CountCol { .. }, _) => true,
                        (FastAggSpec::SumInt4 { .. } | FastAggSpec::AvgInt4 { .. } | FastAggSpec::MinInt4 { .. } | FastAggSpec::MaxInt4 { .. }, 0x00 | 0x04) => true,
                        (FastAggSpec::SumInt8 { .. } | FastAggSpec::AvgInt8 { .. } | FastAggSpec::MinInt8 { .. } | FastAggSpec::MaxInt8 { .. }, 0x00 | 0x05) => true,
                        (FastAggSpec::SumFloat8 { .. } | FastAggSpec::AvgFloat8 { .. } | FastAggSpec::MinFloat8 { .. } | FastAggSpec::MaxFloat8 { .. }, 0x00 | 0x07) => true,
                        _ => false,
                    });
                    if !all_ok {
                        return Ok(false);
                    }
                    for (spec, acc) in specs.iter().copied().zip(accs.iter_mut()) {
                        if !spec.step_scalar(acc, tag, bits)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?,
            };
            if let Some((n, done)) = folded {
                (consumed, finished) = (n, done);
            }
        }
        let out = if !finished && consumed == 0
            && let Some(row) = crate::batch::try_fast_scalar_agg(&mut *self.input, ex, self.calls.iter().map(|c| &c.call), &mut self.ticks)?
        { row } else {
            if !finished {
                let mut batch = crate::batch::RowBatch::new();
                while batch.fill(&mut *self.input, ex)? > 0 {
                    ex.check_interrupts()?;
                    for row in batch.as_slice() { for (spec, acc) in specs.iter().copied().zip(accs.iter_mut()) { spec.step(acc, row)?; } }
                }
            }
            accs.iter().map(FastAgg::finalize).collect::<Result<Vec<_>>>()?
        };
        if eval_opt_qual(ex, &self.having, &out)? {
            self.fast_out.push_back(out);
        } else {
            self.removed += 1;
        }
        Ok(())
    }

    /// Try the 128-row batched single-key `HashAgg` fast path (int4/int8/float8/text).
    fn try_consume_fast_hash(&mut self, ex: &mut Executor) -> Result<bool> {
        if self.split != AggSplit::Simple || self.grouping || !self.rollups.is_empty()
            || self.sets.len() != 1 || self.sets[0].members != [0] || self.keys.len() != 1
            || self.memory.is_some() || self.having.is_some()
            || self.calls.iter().any(|c| c.catalog.is_some() || c.share_from.is_some() || !c.sort_keys.is_empty() || c.collation != 0)
        { return Ok(false); }
        self.spill_disk.configure_from_context(ex.cx);
        let allow_spill = cfg!(not(target_arch = "wasm32"));
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, 0, hash_mem_limit).0;
        let mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let mut spill: Option<HashAggSpill> = None;
        let (slot_order, set_def, disk) = (&mut self.tables[0].slot_order, &self.sets[0], &self.spill_disk);
        let has_order = slot_order.is_some();
        let mut on_group = |ex: &mut Executor, gi: usize, kd: &Datum| -> Result<()> {
            if slot_order.is_some() && let Some(procs) = set_def.hash_procs.as_deref() {
                match tuple_hash(ex, &set_def.key_cols, procs, std::slice::from_ref(kd)) {
                    Ok(h) => { if let Some(o) = slot_order.as_mut() { o.insert(h, gi); } }
                    Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => *slot_order = None,
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        };
        let mut on_spill = |hash: u32, row: &Row, ngroups: usize, est_bytes: usize| -> Result<usize> {
            let mut next_lim = mem_limit;
            if spill.is_none() {
                let entry_size = (est_bytes as f64 / ngroups.max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE);
                let (s, lim) = HashAggSpill::init(0, ngroups.max(64) as f64, entry_size, hash_mem_limit);
                spill = Some(s);
                next_lim = lim;
            }
            if let Some(s) = spill.as_mut() { s.spill_tuple(disk, hash, row)?; }
            Ok(next_lim)
        };
        let mut hooks = crate::batch_hashagg::FastHashHooks {
            mem_limit,
            on_new_group: has_order.then_some(&mut on_group),
            on_spill: allow_spill.then_some(&mut on_spill),
        };
        let Some(out) = crate::batch_hashagg::try_fast_hash_agg(&mut *self.input, ex, &self.keys, self.calls.iter().map(|c| &c.call), &mut self.ticks, &mut hooks)? else {
            return Ok(false);
        };
        if out.spilled {
            self.spill_stats.spilled = true;
            if let Some(s) = spill { s.finish(0, &mut self.spill_batches, &mut self.spill_stats)?; }
        }
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(out.peak_mem_bytes);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        match self.tables[0].slot_order.as_ref().map(SimpleHashOrder::emit_order) {
            Some(order) => {
                let mut rows: Vec<Option<Row>> = out.rows.into_iter().map(Some).collect();
                for gi in order { if let Some(r) = rows[gi].take() { self.fast_out.push_back(r); } }
            }
            None => self.fast_out.extend(out.rows),
        }
        self.emit_set = self.sets.len();
        self.emit_idx = 0;
        Ok(true)
    }

    /// Fast path for single-integer-key `HashAgg` with unboxed scalar accumulators and zero
    /// per-row key/arg allocations.
    fn consume_fast_int_hash(&mut self, ex: &mut Executor) -> Result<()> {
        self.spill_disk.configure_from_context(ex.cx);
        let Some(spec) = self.fast_int_hash.as_ref() else { return Ok(()) };
        let (key_col, key_ty_oid, naggs) = (spec.key_col, spec.key_ty_oid, spec.aggs.len());
        let allow_spill = cfg!(not(target_arch = "wasm32"));
        let hash_mem_limit = hash_mem(ex.cx).max(64 << 10);
        let init_parts = hash_choose_num_partitions(1000.0, DEFAULT_HASH_ENTRY_SIZE, 0, hash_mem_limit).0;
        let mut mem_limit = hash_agg_mem_limit(hash_mem_limit, init_parts);
        let (mut est_bytes, mut peak_mem, mut spill_mode) = (0usize, 0usize, false);
        let mut spill: Option<HashAggSpill> = None;
        self.fast_state.clear(); self.fast_state.active = true;
        let mut map = std::mem::take(&mut self.fast_state.map);
        let mut null_group = self.fast_state.null_group;
        let mut keys = std::mem::take(&mut self.fast_state.keys);
        let mut accs = std::mem::take(&mut self.fast_state.accs);
        let (aggs_spec, mut row) = (spec.aggs.clone(), Row::new());
        while self.input.next_into(ex, &mut row)? {
            ex.tick(&mut self.ticks)?;
            let key = extract_int_key_datum(&row, key_col)?;
            let found = match key { Some(k) => map.get(&k).copied(), None => null_group };
            if let Some(gi) = found {
                let base = gi * naggs;
                for i in 0..naggs { aggs_spec[i].step(&mut accs[base + i], &row)?; }
                continue;
            }
            if allow_spill && !spill_mode && !keys.is_empty() && est_bytes > mem_limit {
                spill_mode = true;
                let entry_size = (est_bytes as f64 / keys.len().max(1) as f64).max(DEFAULT_HASH_ENTRY_SIZE);
                let (s, lim) = HashAggSpill::init(0, keys.len().max(64) as f64, entry_size, hash_mem_limit);
                spill = Some(s); mem_limit = lim;
            }
            if spill_mode {
                if let Some(s) = spill.as_mut() {
                    let hash = match key { Some(k) => hash_bytes_u32(&k.to_le_bytes()), None => hash_bytes_u32(&[]) };
                    s.spill_tuple(&self.spill_disk, hash, &row)?;
                }
                continue;
            }
            let gi = keys.len(); keys.push(key);
            for i in 0..naggs { let mut acc = aggs_spec[i].init(); aggs_spec[i].step(&mut acc, &row)?; accs.push(acc); }
            match key { Some(k) => { map.insert(k, gi); } None => { null_group = Some(gi); } }
            if self.tables[0].slot_order.is_some() && let Some(procs) = self.sets[0].hash_procs.as_deref() {
                let kd = int_key_to_datum(key_ty_oid, key);
                match tuple_hash(ex, &self.sets[0].key_cols, procs, std::slice::from_ref(&kd)) {
                    Ok(h) => { if let Some(order) = self.tables[0].slot_order.as_mut() { order.insert(h, gi); } }
                    Err(e) if e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED => { self.tables[0].slot_order = None; }
                    Err(e) => return Err(e),
                }
            }
            est_bytes = est_bytes.saturating_add(48 + naggs * 32); peak_mem = peak_mem.max(est_bytes);
        }
        if spill_mode { self.spill_stats.spilled = true; if let Some(s) = spill { s.finish(0, &mut self.spill_batches, &mut self.spill_stats)?; } }
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_stats.peak_memory_bytes = self.spill_stats.peak_memory_bytes.max(peak_mem);
        self.spill_stats.disk_kilobytes = self.spill_stats.disk_kilobytes.max(self.spill_disk.peak_block_kilobytes());
        self.fast_state.map = map; self.fast_state.null_group = null_group; self.fast_state.keys = keys; self.fast_state.accs = accs;
        Ok(())
    }

    /// Hashed mode (PG `agg_retrieve_hash_table`): emit in-memory groups, then refill from spilled batches.
    fn next_hashed(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.consumed {
            if self.fast_plain.is_some() { self.consume_fast_plain(ex)?; self.consumed = true; return Ok(self.fast_out.pop_front()); }
            else if self.try_consume_fast_hash(ex)? { self.consumed = true; }
            else if self.fast_int_hash.is_some() { self.consume_fast_int_hash(ex)?; self.consumed = true; }
            else { self.consume(ex)?; self.consumed = true; }
        }
        if let Some(row) = self.fast_out.pop_front() {
            return Ok(Some(row));
        }
        if self.fast_plain.is_some() {
            return Ok(None);
        }
        if self.fast_state.active {
            let Some(spec) = self.fast_int_hash.as_ref() else {
                self.fast_state.active = false;
                return Ok(None);
            };
            let naggs = spec.aggs.len();
            let key_ty_oid = spec.key_ty_oid;
            if self.emit_idx == 0 && self.tables[0].emit_order.is_none() {
                self.tables[0].emit_order = self.tables[0].slot_order.as_ref().map(SimpleHashOrder::emit_order);
            }
            loop {
                let pos = self.emit_idx;
                let gi = match &self.tables[0].emit_order {
                    Some(order) => match order.get(pos) {
                        Some(&g) => g,
                        None => break,
                    },
                    None => {
                        if pos >= self.fast_state.keys.len() {
                            break;
                        }
                        pos
                    }
                };
                self.emit_idx += 1;
                let mut out = Vec::with_capacity(1 + naggs);
                out.push(int_key_to_datum(key_ty_oid, self.fast_state.keys[gi]));
                let base = gi * naggs;
                for i in 0..naggs {
                    out.push(self.fast_state.accs[base + i].finalize()?);
                }
                if eval_opt_qual(ex, &self.having, &out)? {
                    return Ok(Some(out));
                }
                self.removed += 1;
            }
            self.fast_state.clear();
            self.emit_set = self.sets.len();
            self.emit_idx = 0;
        }
        loop {
            while self.emit_set < self.sets.len() {
                let si = self.emit_set;
                if self.emit_idx == 0 && self.tables[si].emit_order.is_none() {
                    self.tables[si].emit_order = self.tables[si].slot_order.as_ref().map(SimpleHashOrder::emit_order);
                }
                let pos = self.emit_idx;
                let gi = match &self.tables[si].emit_order {
                    Some(order) => match order.get(pos) {
                        Some(&g) => g,
                        None => {
                            self.emit_set += 1;
                            self.emit_idx = 0;
                            continue;
                        }
                    },
                    None => {
                        if pos >= self.tables[si].groups.len() {
                            self.emit_set += 1;
                            self.emit_idx = 0;
                            continue;
                        }
                        pos
                    }
                };
                self.emit_idx += 1;
                let group = &mut self.tables[si].groups[gi];
                if let Some(out) = emit_group(ex, &self.calls, &self.sets[si], self.grouping, group, &self.having)? {
                    return Ok(Some(out));
                }
                self.removed += 1;
            }
            if !self.refill_hash_table(ex)? {
                return Ok(None);
            }
        }
    }

    /// Streaming mode (`Sorted` input): a group ends when the next row's keys differ.
    fn next_sorted(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            if self.input_done {
                // The last group is the only one still open: its result (or the end) is the answer.
                let Some(mut group) = self.cur.take() else {
                    return Ok(None);
                };
                let out = emit_group(ex, &self.calls, &self.sets[0], false, &mut group, &self.having)?;
                self.removed += u64::from(out.is_none());
                return Ok(out);
            }
            let row = match self.input.next(ex)? {
                Some(r) => r,
                None => {
                    self.input_done = true;
                    continue;
                }
            };
            ex.tick(&mut self.ticks)?;
            let kv = eval_exprs(ex, &self.keys, &row)?;
            let same = match &self.cur {
                Some(g) => keys_match(ex, &self.key_types, &g.keys, &kv)?,
                None => false,
            };
            if same {
                if let Some(g) = self.cur.as_mut() {
                    feed_row(ex, &self.calls, &mut g.insts, &row, None)?;
                }
                continue;
            }
            let mut fresh = Group { place: 0, keys: kv, insts: new_instances(ex, &self.calls, &row)? };
            feed_row(ex, &self.calls, &mut fresh.insts, &row, None)?;
            if let Some(mut finished) = self.cur.replace(fresh) {
                if let Some(out) = emit_group(ex, &self.calls, &self.sets[0], false, &mut finished, &self.having)? {
                    return Ok(Some(out));
                }
                self.removed += 1;
            }
        }
    }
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
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::cell::Cell;

    use pgarbor_common::Oid;
    use pgarbor_plan::plan::SortKeySpec;
    use pgarbor_types::oids;

    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// Feeds fixed rows; `rescan` restarts them.
    struct VecSource {
        original: Vec<Row>,
        rows: VecDeque<Row>,
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            Ok(self.rows.pop_front())
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.rows = self.original.iter().cloned().collect();
            Ok(())
        }
    }

    fn int4() -> TypeId {
        TypeId { oid: oids::INT4, typmod: -1 }
    }

    fn int8() -> TypeId {
        TypeId { oid: oids::INT8, typmod: -1 }
    }

    fn text() -> TypeId {
        TypeId { oid: oids::TEXT, typmod: -1 }
    }

    fn bool_ty() -> TypeId {
        TypeId { oid: oids::BOOL, typmod: -1 }
    }

    fn call(agg: Oid, args: Vec<BoundExpr>, arg_types: Vec<TypeId>, result: TypeId) -> AggCall {
        AggCall {
            agg,
            name: "agg".to_string(),
            args,
            direct_args: Vec::new(),
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            result_type: result,
            arg_types,
        }
    }

    fn count_star() -> AggCall {
        AggCall { star: true, ..call(2803, Vec::new(), Vec::new(), int8()) }
    }

    fn sum_int4(col: u32) -> AggCall {
        call(2108, vec![BoundExpr::input_ref(col, int4())], vec![int4()], int8())
    }

    fn operator(
        input: Vec<Row>,
        keys: Vec<BoundExpr>,
        aggs: Vec<AggCall>,
        grouping: Option<Vec<Vec<usize>>>,
        sorted: bool,
    ) -> Result<AggregateOp> {
        let nkeys = keys.len();
        let grouping_flag = grouping.is_some();
        let set_lists: Vec<Vec<usize>> = match &grouping {
            Some(lists) => lists.clone(),
            None => vec![(0..nkeys).collect()],
        };
        let mut sets = Vec::new();
        for members in &set_lists {
            sets.push(make_set(members, &keys)?);
        }
        let tables: Vec<SetTable> = (0..sets.len()).map(|_| SetTable::default()).collect();
        let key_types = keys.iter().map(|k| (k.ty, k.collation)).collect();
        let calls: Vec<AggCallRt> = aggs.iter().map(build_call).collect();
        let source = VecSource { original: input.clone(), rows: input.into() };
        Ok(AggregateOp {
            input: Box::new(source), rollups: Vec::new(), queue: Default::default(),
            sorted_mode: sorted && !grouping_flag && nkeys > 0, keys, key_types, calls, sets,
            grouping: grouping_flag, having: None, ticks: 0, consumed: false, tables,
            emit_set: 0, emit_idx: 0, input_done: false, cur: None, memory: None, removed: 0,
            split: Default::default(), place: None, merge: Vec::new(), spill_disk: SpillDiskUsage::new(),
            spill_batches: Vec::new(), spill_stats: HashSpillStats { batches: 1, ..HashSpillStats::default() },
            fast_plain: None, fast_int_hash: None, fast_state: FastIntHashState::default(), fast_out: VecDeque::new(),
        })
    }

    fn drain(op: &mut AggregateOp, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(row) = op.next(ex)? {
            out.push(row);
        }
        Ok(out)
    }

    /// Run `f` over an executor backed by the test catalog and an in-memory transaction.
    fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(12345u128);
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    #[test]
    fn grouping_set_masks_for_two_keys() {
        // GROUPING SETS ((a), (b), ()) over two keys: masks 2, 1 and 3.
        let keys = vec![BoundExpr::input_ref(0, int4()), BoundExpr::input_ref(1, int4())];
        let a = make_set(&[0], &keys).expect("set a");
        let b = make_set(&[1], &keys).expect("set b");
        let empty = make_set(&[], &keys).expect("empty set");
        assert_eq!((a.mask, b.mask, empty.mask), (2, 1, 3));
    }

    #[test]
    fn grouping_set_rejects_unknown_key() {
        let keys = vec![BoundExpr::input_ref(0, int4())];
        assert!(make_set(&[1], &keys).is_err());
    }

    #[test]
    fn build_call_records_argument_key_columns() {
        let c = build_call(&sum_int4(0));
        assert_eq!(c.distinct_cols.len(), 1);
        assert!(c.order_exprs.is_empty());
        assert!(c.sort_keys.is_empty());
    }

    #[test]
    fn plain_count_star_over_empty_input_yields_one_row() {
        let mut op = operator(Vec::new(), Vec::new(), vec![count_star()], None, false).expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(rows, vec![vec![Datum::Int8(0)]]);
    }

    #[test]
    fn plain_sum_over_empty_input_is_null() {
        let mut op = operator(Vec::new(), Vec::new(), vec![sum_int4(0)], None, false).expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(rows, vec![vec![Datum::Null]]);
    }

    #[test]
    fn hashed_sum_groups_in_first_appearance_order_with_null_key() {
        let input = vec![
            vec![Datum::Int4(1), Datum::Int4(10)],
            vec![Datum::Null, Datum::Int4(5)],
            vec![Datum::Int4(1), Datum::Int4(20)],
            vec![Datum::Null, Datum::Int4(7)],
        ];
        let mut op = operator(input, vec![BoundExpr::input_ref(0, int4())], vec![sum_int4(1)], None, false)
            .expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(
            rows,
            vec![
                vec![Datum::Int4(1), Datum::Int8(30)],
                vec![Datum::Null, Datum::Int8(12)],
            ]
        );
    }

    #[test]
    fn grouping_sets_emit_masks_and_empty_set_row() {
        let keys = vec![BoundExpr::input_ref(0, int4()), BoundExpr::input_ref(1, int4())];
        let sets = Some(vec![vec![0], vec![1], vec![]]);
        let input = vec![vec![Datum::Int4(1), Datum::Int4(2)]];
        let mut op = operator(input, keys.clone(), vec![count_star()], sets.clone(), false).expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(
            rows,
            vec![
                vec![Datum::Int4(1), Datum::Null, Datum::Int8(1), Datum::Int8(2)],
                vec![Datum::Null, Datum::Int4(2), Datum::Int8(1), Datum::Int8(1)],
                vec![Datum::Null, Datum::Null, Datum::Int8(1), Datum::Int8(3)],
            ]
        );
        let mut empty_op = operator(Vec::new(), keys, vec![count_star()], sets, false).expect("op");
        let empty_rows = with_executor(|ex| drain(&mut empty_op, ex)).expect("run");
        assert_eq!(empty_rows, vec![vec![Datum::Null, Datum::Null, Datum::Int8(0), Datum::Int8(3)]]);
    }

    #[test]
    fn string_agg_respects_order_by() {
        let mut agg = call(
            3538,
            vec![BoundExpr::input_ref(0, text()), BoundExpr::constant(Datum::Text(",".to_string()), text())],
            vec![text(), text()],
            text(),
        );
        agg.order_by = vec![SortKeySpec {
            expr: BoundExpr::input_ref(1, int4()),
            descending: true,
            nulls_first: false,
            collation: 0,
            using_op: None,
        }];
        let input = vec![
            vec![Datum::Text("a".to_string()), Datum::Int4(1)],
            vec![Datum::Text("c".to_string()), Datum::Int4(3)],
            vec![Datum::Text("b".to_string()), Datum::Int4(2)],
        ];
        let mut op = operator(input, Vec::new(), vec![agg], None, false).expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(rows, vec![vec![Datum::Text("c,b,a".to_string())]]);
    }

    #[test]
    fn count_distinct_skips_duplicates_and_nulls() {
        let mut agg = call(2147, vec![BoundExpr::input_ref(0, int4())], vec![int4()], int8());
        agg.distinct = true;
        let input = vec![
            vec![Datum::Int4(1)],
            vec![Datum::Int4(1)],
            vec![Datum::Null],
            vec![Datum::Int4(2)],
        ];
        let mut op = operator(input, Vec::new(), vec![agg], None, false).expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(rows, vec![vec![Datum::Int8(2)]]);
    }

    #[test]
    fn filter_clause_restricts_input_rows() {
        let mut agg = sum_int4(1);
        agg.filter = Some(BoundExpr::input_ref(0, bool_ty()));
        let input = vec![
            vec![Datum::Bool(true), Datum::Int4(4)],
            vec![Datum::Bool(false), Datum::Int4(100)],
            vec![Datum::Null, Datum::Int4(1000)],
            vec![Datum::Bool(true), Datum::Int4(6)],
        ];
        let mut op = operator(input, Vec::new(), vec![agg], None, false).expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(rows, vec![vec![Datum::Int8(10)]]);
    }

    #[test]
    fn sorted_strategy_streams_consecutive_groups() {
        let input = vec![
            vec![Datum::Int4(1), Datum::Int4(1)],
            vec![Datum::Int4(1), Datum::Int4(2)],
            vec![Datum::Int4(2), Datum::Int4(3)],
        ];
        let mut op = operator(input, vec![BoundExpr::input_ref(0, int4())], vec![sum_int4(1)], None, true)
            .expect("op");
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert_eq!(
            rows,
            vec![
                vec![Datum::Int4(1), Datum::Int8(3)],
                vec![Datum::Int4(2), Datum::Int8(3)],
            ]
        );
    }

    #[test]
    fn having_filters_finalized_groups() {
        let input = vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]];
        let mut op = operator(input, Vec::new(), vec![count_star()], None, false).expect("op");
        op.having = Some(BoundExpr::bool_const(false));
        let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
        assert!(rows.is_empty());
    }

    struct WorkMemGuc(&'static str);

    impl crate::context::GucAccess for WorkMemGuc {
        fn get(&self, name: &str) -> Option<String> {
            if name.eq_ignore_ascii_case("work_mem") { Some(self.0.to_string()) } else { None }
        }
        fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
            NoGuc.set(name, value, is_local)
        }
        fn check_setting(&self, name: &str, value: &str) -> Result<()> {
            NoGuc.check_setting(name, value)
        }
        fn check_reset(&self, name: &str) -> Result<()> {
            NoGuc.check_reset(name)
        }
        fn check_parameter_name(&self, name: &str) -> Result<()> {
            NoGuc.check_parameter_name(name)
        }
        fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
            NoGuc.settings()
        }
    }

    fn with_work_mem<T>(work_mem: &'static str, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = WorkMemGuc(work_mem);
        let services = NoServices;
        let rng = Cell::new(12345u128);
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    #[test]
    fn hashed_agg_spills_to_disk_and_matches_in_memory() {
        let input: Vec<Row> = (1..=6000i32)
            .map(|i| vec![Datum::Int4((i * 7919) % 3000), Datum::Int4(i)])
            .collect();

        let in_mem_rows = with_work_mem("16MB", |ex| {
            let mut op = operator(
                input.clone(),
                vec![BoundExpr::input_ref(0, int4())],
                vec![count_star(), sum_int4(1)],
                None,
                false,
            )?;
            let out = drain(&mut op, ex)?;
            assert!(!op.spill_stats().spilled);
            assert_eq!(op.spill_stats().batches, 1);
            assert_eq!(op.spill_stats().disk_kilobytes, 0);
            Ok(out)
        })
        .expect("in-memory hash agg");

        let (spilled_rows, stats) = with_work_mem("64kB", |ex| {
            let mut op = operator(
                input,
                vec![BoundExpr::input_ref(0, int4())],
                vec![count_star(), sum_int4(1)],
                None,
                false,
            )?;
            let out = drain(&mut op, ex)?;
            assert_eq!(op.spill_disk.current_bytes(), 0);
            Ok((out, op.spill_stats()))
        })
        .expect("spilled hash agg");

        assert!(stats.spilled);
        assert!(stats.batches > 1);
        assert!(stats.disk_kilobytes > 0);
        assert_eq!(spilled_rows.len(), 3000);

        let key = |r: &Row| match r[0] {
            Datum::Int4(v) => v,
            _ => -1,
        };
        let mut a = in_mem_rows;
        let mut b = spilled_rows;
        a.sort_by_key(key);
        b.sort_by_key(key);
        assert_eq!(b, a);
    }

    #[test]
    fn final_agg_over_sort_append_combines_in_sorted_order_and_keeps_stats_slots() {
        use pgarbor_plan::plan::{AppendNode, OutCol, SortNode, ValuesScan};
        let make_part = |values: Vec<Vec<i32>>| {
            let rows: Vec<Vec<BoundExpr>> = values
                .into_iter()
                .map(|r| vec![BoundExpr::constant(Datum::Int4(r[0]), int4()), BoundExpr::constant(Datum::Int4(r[1]), int4())])
                .collect();
            let vscan = PlanNode::new(
                NodeKind::ValuesScan(ValuesScan::new(rows, None)),
                vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "v".into(), ty: int4() }],
            );
            PlanNode::new(
                NodeKind::Aggregate(Box::new(AggregateNode {
                    split: AggSplit::Partial,
                    strategy: AggStrategy::Hashed,
                    input: vscan,
                    group_keys: vec![BoundExpr::input_ref(0, int4())],
                    aggs: vec![sum_int4(1)],
                    grouping_sets: None,
                    expected_groups: vec![2.0],
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                    having: None,
                })),
                vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
            )
        };
        let append = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![make_part(vec![vec![3, 10], vec![1, 5]]), make_part(vec![vec![2, 7], vec![1, 4]])],
                ..AppendNode::default()
            }),
            vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
        );
        let sort = PlanNode::new(
            NodeKind::Sort(Box::new(SortNode {
                input: append,
                keys: vec![SortKeySpec { expr: BoundExpr::input_ref(0, int4()), descending: false, nulls_first: false, collation: 0, using_op: None }],
                limit: None,
                presorted: 0,
            })),
            vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
        );
        let final_node = AggregateNode {
            split: AggSplit::Final,
            strategy: AggStrategy::Sorted,
            input: sort,
            group_keys: vec![BoundExpr::input_ref(0, int4())],
            aggs: vec![sum_int4(1)],
            grouping_sets: None,
            expected_groups: vec![3.0],
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            having: None,
        };
        let final_node = PlanNode::new(
            NodeKind::Aggregate(Box::new(final_node)),
            vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
        );
        let plan = pgarbor_plan::plan::Plan {
            kind: pgarbor_plan::plan::PlanKind::Select,
            root: final_node.clone(),
            subplans: Vec::new(),
            ctes: Vec::new(),
            output: Vec::new(),
            param_types: Vec::new(),
            view_access: Vec::new(),
            depends_on_role: false,
            deps: Default::default(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            catalog_version: Default::default(),
        };
        let NodeKind::Aggregate(final_agg) = &final_node.kind else {
            panic!("expected aggregate");
        };
        with_executor(|ex| {
            let stats = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let mut b = BuildCtx::new(&plan, ex.cx);
            b.stats = Some(std::rc::Rc::clone(&stats));
            let _root_idx = b.number();
            let mut op = build_aggregate(&final_node, final_agg, &mut b)?;
            // Final (0), Sort (1), Append (2), Partial1 (3), Values1 (4), Partial2 (5), Values2 (6)
            assert_eq!(stats.borrow().len(), 7);
            let mut out = Vec::new();
            while let Some(row) = op.next(ex)? {
                out.push(row);
            }
            assert_eq!(
                out,
                vec![
                    vec![Datum::Int4(1), Datum::Int8(9)],
                    vec![Datum::Int4(2), Datum::Int8(7)],
                    vec![Datum::Int4(3), Datum::Int8(10)],
                ]
            );
            assert_eq!(stats.borrow()[1].loops, 1);
            assert_eq!(stats.borrow()[1].rows, 4.0);
            Ok(())
        })
        .expect("final agg over sort->append");
    }

    #[test]
    fn input_presorted_by_matches_plain_sort_prefix_only() {
        use pgarbor_plan::plan::{OutCol, SortNode, ValuesScan};
        let sort_child = |keys: Vec<SortKeySpec>| {
            let vscan = PlanNode::new(
                NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)),
                vec![OutCol { name: "a".into(), ty: int4() }],
            );
            PlanNode::new(
                NodeKind::Sort(Box::new(SortNode { input: vscan, keys, limit: None, presorted: 0 })),
                vec![OutCol { name: "a".into(), ty: int4() }],
            )
        };
        let asc_spec = SortKeySpec { expr: BoundExpr::input_ref(0, int4()), descending: false, nulls_first: false, collation: 0, using_op: None };
        let desc_spec = SortKeySpec { descending: true, nulls_first: true, ..asc_spec.clone() };
        let rt_asc = vec![SortKeyRt::from_spec(&asc_spec)];

        let make_node = |strategy: AggStrategy, input: PlanNode, group_keys: Vec<BoundExpr>| AggregateNode {
            strategy,
            input,
            group_keys,
            aggs: Vec::new(),
            grouping_sets: None,
            expected_groups: vec![1.0],
            having: None,
            split: AggSplit::Simple,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        };

        assert!(input_presorted_by(&make_node(AggStrategy::Plain, sort_child(vec![asc_spec.clone()]), Vec::new()), &rt_asc));
        assert!(!input_presorted_by(&make_node(AggStrategy::Plain, sort_child(vec![desc_spec]), Vec::new()), &rt_asc));
        assert!(!input_presorted_by(&make_node(AggStrategy::Hashed, sort_child(vec![asc_spec.clone()]), Vec::new()), &rt_asc));
        assert!(input_presorted_by(
            &make_node(
                AggStrategy::Sorted,
                sort_child(vec![SortKeySpec { expr: BoundExpr::input_ref(1, int4()), ..asc_spec.clone() }, asc_spec]),
                vec![BoundExpr::input_ref(1, int4())],
            ),
            &rt_asc
        ));
    }

    #[test]
    fn simplehash_order_matches_pg187_hash_array_union_vectors() {
        // PG 18.7 hash_array() values for array[1,2..9].
        let hashes: [u32; 8] = [
            2_207_167_025, // {1,2}
            1_044_587_730, // {1,3}
            61_604_966,    // {1,4}
            4_037_384_887, // {1,5}
            1_638_713_387, // {1,6}
            93_888_826,    // {1,7}
            3_320_049_471, // {1,8}
            2_745_060_633, // {1,9}
        ];
        let run = |count: usize, est_rows: f64| -> Vec<usize> {
            let nbuckets = hash_choose_num_buckets(DEFAULT_HASH_ENTRY_SIZE, est_rows, 4 << 20);
            let mut order = SimpleHashOrder::new(nbuckets);
            for (gi, &h) in hashes.iter().take(count).enumerate() {
                order.insert(murmurhash32(h), gi);
            }
            order.emit_order()
        };
        // union.out:550 — 4 estimated input rows, 3 distinct arrays ({1,4}, {1,2}, {1,3})
        assert_eq!(run(3, 4.0), vec![2, 0, 1]);
        // 5 estimated rows -> size=8: {1,2}, {1,4}, {1,3}
        assert_eq!(run(3, 5.0), vec![0, 2, 1]);
        // 4 distinct, 5 estimated -> {1,2}, {1,4}, {1,5}, {1,3}
        assert_eq!(run(4, 5.0), vec![0, 2, 3, 1]);
        // 5 distinct, 6 estimated -> {1,2}, {1,6}, {1,4}, {1,5}, {1,3}
        assert_eq!(run(5, 6.0), vec![0, 4, 2, 3, 1]);
        // 8 distinct, 8 estimated -> grows 8->16 on the 8th insert: {1,9},{1,2},{1,6},{1,8},{1,4},{1,5},{1,3},{1,7}
        assert_eq!(run(8, 8.0), vec![7, 0, 4, 6, 2, 3, 1, 5]);
    }

    #[test]
    fn simplehash_order_clear_resets_to_initial_capacity() {
        let mut order = SimpleHashOrder::new(4);
        assert_eq!(order.slots.len(), 4);
        for gi in 0..8 {
            order.insert(murmurhash32(gi as u32), gi);
        }
        assert!(order.slots.len() > 4);
        order.clear();
        assert_eq!(order.members, 0);
        assert_eq!(order.slots.len(), 4);
        assert!(order.emit_order().is_empty());
    }

    #[test]
    fn nondeterministic_collation_groups_merge_and_keep_first_representative() -> Result<()> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let def = |name: &str, val: &str| DefItem {
            name: name.to_string(),
            value: Some(DefVal::Str(val.to_string())),
            pos: None,
            arg_pos: None,
        };
        let mut coll_oid = 0;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            coll_oid = t
                .create_collation(
                    false,
                    &QName::new(None, "ci"),
                    None,
                    &[def("provider", "icu"), def("locale", "und-u-ks-level2"), def("deterministic", "false")],
                )?
                .expect("ci collation");
            Ok(())
        })?;
        let key_expr = BoundExpr { collation: coll_oid, ..BoundExpr::input_ref(0, text()) };
        for (input, want_rep, sorted) in [
            (
                vec![
                    vec![Datum::Text("b".into()), Datum::Int4(1)],
                    vec![Datum::Text("B".into()), Datum::Int4(2)],
                    vec![Datum::Text("".into()), Datum::Int4(3)],
                ],
                "b",
                false,
            ),
            (
                vec![
                    vec![Datum::Text("B".into()), Datum::Int4(2)],
                    vec![Datum::Text("b".into()), Datum::Int4(1)],
                    vec![Datum::Text("".into()), Datum::Int4(3)],
                ],
                "B",
                false,
            ),
            (
                vec![
                    vec![Datum::Text("B".into()), Datum::Int4(2)],
                    vec![Datum::Text("b".into()), Datum::Int4(1)],
                    vec![Datum::Text("".into()), Datum::Int4(3)],
                ],
                "B",
                true,
            ),
        ] {
            let mut op = operator(input, vec![key_expr.clone()], vec![count_star(), sum_int4(1)], None, sorted)?;
            let guc = NoGuc;
            let services = NoServices;
            let rng = Cell::new(12345u128);
            let se = SessionEnv::new(env.clone(), pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
            let mut txn = MemTxn::new();
            let mut cx = ExecContext::new(&mut txn, se);
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, &mut cx);
            let rows = drain(&mut op, &mut ex)?;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0], vec![Datum::Text(want_rep.into()), Datum::Int8(2), Datum::Int8(3)]);
            assert_eq!(rows[1], vec![Datum::Text("".into()), Datum::Int8(1), Datum::Int8(3)]);
        }
        Ok(())
    }

    #[test]
    fn fast_agg_int_overflow_and_float_edge_cases() {
        // sum(int4) -> int8 overflow raises 22003 "bigint out of range" if final sum exceeds i64.
        let mut s4 = FastAgg::SumInt4 { sum: i128::from(i64::MAX) + 1, has: true };
        let err = s4.finalize().unwrap_err();
        assert_eq!(err.sqlstate.code(), "22003");
        assert_eq!(err.message, "bigint out of range");
        s4 = FastAgg::SumInt4 { sum: i128::from(i32::MAX) * 3, has: true };
        assert_eq!(s4.finalize().unwrap(), Datum::Int8(6_442_450_941));

        // sum(int8) -> numeric handles i128 overflow seamlessly.
        let spec8 = FastAggSpec::SumInt8 { arg: FastArg::Col(0) };
        let mut s8 = FastAgg::SumInt8 { sum: i128::MAX - 2, has: true, overflow: None };
        spec8.step(&mut s8, &[Datum::Int8(10)]).unwrap();
        assert!(matches!(s8, FastAgg::SumInt8 { overflow: Some(_), .. }));
        let want = arith::add(&Numeric::from_i128(i128::MAX - 2), &Numeric::from_i64(10)).unwrap();
        assert_eq!(s8.finalize().unwrap(), Datum::Numeric(want));

        // avg(int8) -> numeric handles i128 overflow seamlessly.
        let spec_a8 = FastAggSpec::AvgInt8 { arg: FastArg::Col(0) };
        let mut a8 = FastAgg::AvgInt { sum: i128::MAX, n: 1, overflow: None };
        spec_a8.step(&mut a8, &[Datum::Int8(1)]).unwrap();
        let want_avg = arith::div(
            &arith::add(&Numeric::from_i128(i128::MAX), &Numeric::from_i64(1)).unwrap(),
            &Numeric::from_i64(2),
        )
        .unwrap();
        assert_eq!(a8.finalize().unwrap(), Datum::Numeric(want_avg));

        // min/max(float8): NaN > +Inf, NaN ties replace, -0.0 / +0.0 ties replace.
        let min_f8 = FastAggSpec::MinFloat8 { arg: FastArg::Col(0) };
        let max_f8 = FastAggSpec::MaxFloat8 { arg: FastArg::Col(0) };
        let f8 = |d: Datum| match d {
            Datum::Float8(v) => v,
            other => panic!("expected Float8, got {other:?}"),
        };
        let mut mn = min_f8.init();
        min_f8.step(&mut mn, &[Datum::Float8(f64::NAN)]).unwrap();
        min_f8.step(&mut mn, &[Datum::Float8(f64::INFINITY)]).unwrap();
        assert_eq!(mn.finalize().unwrap(), Datum::Float8(f64::INFINITY));
        min_f8.step(&mut mn, &[Datum::Float8(-0.0)]).unwrap();
        min_f8.step(&mut mn, &[Datum::Float8(0.0)]).unwrap();
        assert_eq!(f8(mn.finalize().unwrap()).to_bits(), 0.0f64.to_bits());
        min_f8.step(&mut mn, &[Datum::Float8(-0.0)]).unwrap();
        assert_eq!(f8(mn.finalize().unwrap()).to_bits(), (-0.0f64).to_bits());

        let mut mx = max_f8.init();
        max_f8.step(&mut mx, &[Datum::Float8(f64::INFINITY)]).unwrap();
        max_f8.step(&mut mx, &[Datum::Float8(f64::NAN)]).unwrap();
        assert!(f8(mx.finalize().unwrap()).is_nan());
        max_f8.step(&mut mx, &[Datum::Float8(1.0)]).unwrap();
        assert!(f8(mx.finalize().unwrap()).is_nan());
    }

    #[test]
    fn fast_agg_binary_expr_arithmetic_null_and_overflow() {
        // int4: sum/avg/min/max/count over (col0 + col1), (col0 - col1), (col0 * col1).
        let add_i4 = FastArg::Int4Op { op: FastBinOp::Add, lhs: 0, rhs: 1 };
        let sub_i4 = FastArg::Int4Op { op: FastBinOp::Sub, lhs: 0, rhs: 1 };
        let mul_i4 = FastArg::Int4Op { op: FastBinOp::Mul, lhs: 0, rhs: 1 };

        let spec_sum = FastAggSpec::SumInt4 { arg: add_i4 };
        let spec_cnt = FastAggSpec::CountCol { arg: add_i4 };
        let spec_min = FastAggSpec::MinInt4 { arg: sub_i4 };
        let spec_max = FastAggSpec::MaxInt4 { arg: mul_i4 };
        let spec_avg = FastAggSpec::AvgInt4 { arg: add_i4 };

        let mut a_sum = spec_sum.init();
        let mut a_cnt = spec_cnt.init();
        let mut a_min = spec_min.init();
        let mut a_max = spec_max.init();
        let mut a_avg = spec_avg.init();

        // NULL propagation must NOT raise overflow even when the non-null operand is i32::MAX.
        for row in [
            [Datum::Null, Datum::Int4(i32::MAX)],
            [Datum::Int4(i32::MAX), Datum::Null],
            [Datum::Null, Datum::Null],
        ] {
            spec_sum.step(&mut a_sum, &row).unwrap();
            spec_cnt.step(&mut a_cnt, &row).unwrap();
            spec_min.step(&mut a_min, &row).unwrap();
            spec_max.step(&mut a_max, &row).unwrap();
            spec_avg.step(&mut a_avg, &row).unwrap();
        }
        assert_eq!(a_sum.finalize().unwrap(), Datum::Null);
        assert_eq!(a_cnt.finalize().unwrap(), Datum::Int8(0));
        assert_eq!(a_min.finalize().unwrap(), Datum::Null);
        assert_eq!(a_max.finalize().unwrap(), Datum::Null);
        assert_eq!(a_avg.finalize().unwrap(), Datum::Null);

        for row in [
            [Datum::Int4(10), Datum::Int4(3)],
            [Datum::Int4(-4), Datum::Int4(6)],
            [Datum::Int4(7), Datum::Null],
        ] {
            spec_sum.step(&mut a_sum, &row).unwrap();
            spec_cnt.step(&mut a_cnt, &row).unwrap();
            spec_min.step(&mut a_min, &row).unwrap();
            spec_max.step(&mut a_max, &row).unwrap();
            spec_avg.step(&mut a_avg, &row).unwrap();
        }
        assert_eq!(a_sum.finalize().unwrap(), Datum::Int8(15));
        assert_eq!(a_cnt.finalize().unwrap(), Datum::Int8(2));
        assert_eq!(a_min.finalize().unwrap(), Datum::Int4(-10));
        assert_eq!(a_max.finalize().unwrap(), Datum::Int4(30));
        assert_eq!(
            a_avg.finalize().unwrap(),
            Datum::Numeric(arith::div(&Numeric::from_i128(15), &Numeric::from_i64(2)).unwrap())
        );

        // int4 overflow raises 22003 "integer out of range" (including count(a + b)).
        for (arg, row) in [
            (add_i4, [Datum::Int4(i32::MAX), Datum::Int4(1)]),
            (sub_i4, [Datum::Int4(i32::MIN), Datum::Int4(1)]),
            (mul_i4, [Datum::Int4(i32::MAX), Datum::Int4(2)]),
        ] {
            let s = FastAggSpec::SumInt4 { arg };
            let err = s.step(&mut s.init(), &row).unwrap_err();
            assert_eq!(err.sqlstate.code(), "22003");
            assert_eq!(err.message, "integer out of range");

            let c = FastAggSpec::CountCol { arg };
            let err = c.step(&mut c.init(), &row).unwrap_err();
            assert_eq!(err.sqlstate.code(), "22003");
            assert_eq!(err.message, "integer out of range");
        }

        // int8 overflow raises 22003 "bigint out of range", NULL skips overflow.
        let add_i8 = FastArg::Int8Op { op: FastBinOp::Add, lhs: 0, rhs: 1 };
        let sub_i8 = FastArg::Int8Op { op: FastBinOp::Sub, lhs: 0, rhs: 1 };
        let mul_i8 = FastArg::Int8Op { op: FastBinOp::Mul, lhs: 0, rhs: 1 };
        let s8 = FastAggSpec::SumInt8 { arg: add_i8 };
        let mut a8 = s8.init();
        s8.step(&mut a8, &[Datum::Int8(i64::MAX), Datum::Null]).unwrap();
        assert_eq!(a8.finalize().unwrap(), Datum::Null);
        for (arg, row) in [
            (add_i8, [Datum::Int8(i64::MAX), Datum::Int8(1)]),
            (sub_i8, [Datum::Int8(i64::MIN), Datum::Int8(1)]),
            (mul_i8, [Datum::Int8(i64::MAX), Datum::Int8(2)]),
        ] {
            let spec = FastAggSpec::SumInt8 { arg };
            let err = spec.step(&mut spec.init(), &row).unwrap_err();
            assert_eq!(err.sqlstate.code(), "22003");
            assert_eq!(err.message, "bigint out of range");
        }

        // float8 overflow and mul underflow raise exact PG 18.7 22003 messages; NULL skips errors.
        let add_f8 = FastArg::Float8Op { op: FastBinOp::Add, lhs: 0, rhs: 1 };
        let mul_f8 = FastArg::Float8Op { op: FastBinOp::Mul, lhs: 0, rhs: 1 };
        let sf8 = FastAggSpec::SumFloat8 { arg: add_f8 };
        let mut af8 = sf8.init();
        sf8.step(&mut af8, &[Datum::Float8(f64::MAX), Datum::Null]).unwrap();
        assert_eq!(af8.finalize().unwrap(), Datum::Null);
        let err = sf8.step(&mut af8, &[Datum::Float8(f64::MAX), Datum::Float8(f64::MAX)]).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22003");
        assert_eq!(err.message, "value out of range: overflow");

        let mf8 = FastAggSpec::SumFloat8 { arg: mul_f8 };
        let err = mf8.step(&mut mf8.init(), &[Datum::Float8(1e-200), Datum::Float8(1e-200)]).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22003");
        assert_eq!(err.message, "value out of range: underflow");
        // Inf + Inf is Inf (not overflow).
        sf8.step(&mut af8, &[Datum::Float8(f64::INFINITY), Datum::Float8(f64::INFINITY)]).unwrap();
        assert_eq!(af8.finalize().unwrap(), Datum::Float8(f64::INFINITY));
    }
}
