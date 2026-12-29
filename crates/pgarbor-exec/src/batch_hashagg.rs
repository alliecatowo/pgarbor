//! Vectorized 128-row batched `HashAgg` fast path for plain single-key `GROUP BY`.
//!
//! Reuses [`crate::batch::RowBatch`] and [`crate::batch::FastScalarAgg`] with unboxed
//! column-oriented (SoA) accumulators and exact PostgreSQL 18.7 semantics for `NULL` keys,
//! empty input (0 groups), `i32`/`i64` overflow promotion to `Numeric`, `float8` `NaN`/`-0.0`/
//! `±Inf` (including PG `NaN` and `-0.0`/`+0.0` equality in `GROUP BY`), deterministic C/default
//! collation checks for `text` keys, and spill-aware `work_mem` caps.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::AggCall;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::numeric::{arith, Numeric};
use pgarbor_types::{oids, Datum, TypeEnv};

use crate::batch::{add_int8_exact, step_float8_avg, step_float8_sum, FastScalarAgg, RowBatch, BATCH_SIZE};
use crate::runtime::{Executor, Row, RowSource};
use crate::spill::hash_bytes_u32;

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

#[derive(Clone, Copy)]
struct FastBuildHasher(u64);
struct FastHasher(u64);

impl Default for FastBuildHasher {
    fn default() -> Self { Self(std::collections::hash_map::RandomState::new().hash_one(0u64)) }
}
impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher { FastHasher(self.0) }
}
impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 { self.0 ^ (self.0 >> 32) }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let mut b = [0u8; 8]; b.copy_from_slice(c);
            self.0 = (self.0.rotate_left(5) ^ u64::from_ne_bytes(b)).wrapping_mul(FX_SEED);
        }
        let r = chunks.remainder();
        if !r.is_empty() {
            let mut b = [0u8; 8]; b[..r.len()].copy_from_slice(r);
            self.0 = (self.0.rotate_left(5) ^ u64::from_ne_bytes(b)).wrapping_mul(FX_SEED);
        }
    }
    #[inline]
    fn write_i32(&mut self, i: i32) { self.0 = (self.0.rotate_left(5) ^ (i as u32 as u64)).wrapping_mul(FX_SEED); }
    #[inline]
    fn write_i64(&mut self, i: i64) { self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(FX_SEED); }
    #[inline]
    fn write_u64(&mut self, i: u64) { self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(FX_SEED); }
}

/// Supported single-column `GROUP BY` key types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashKeyKind { Int4, Int8, Float8, Text }

/// True iff `collation` guarantees byte-wise equality matching `HashMap<String, _>`.
#[inline]
pub fn is_deterministic_text_collation(env: &dyn TypeEnv, collation: Oid) -> bool {
    match collation {
        0 | oids::C_COLLATION => true,
        oids::DEFAULT_COLLATION => !env.database_text().icu,
        _ => false,
    }
}

/// Canonical bit key for PG `GROUP BY float8`: all `NaN`s equal, `-0.0` equals `+0.0`.
#[inline]
fn canonical_float8_bits(v: f64) -> u64 {
    if v.is_nan() { f64::NAN.to_bits() } else if v == 0.0 { 0.0f64.to_bits() } else { v.to_bits() }
}

/// Compiled plan for the 128-row batched single-key `HashAgg` fast path.
#[derive(Clone, Debug)]
pub struct FastHashPlan { pub key_col: usize, pub key_kind: HashKeyKind, pub aggs: Vec<FastScalarAgg> }

impl FastHashPlan {
    /// Compile a single-key `HashAgg` plan when all safety preconditions hold.
    pub fn compile<'a>(
        env: &dyn TypeEnv,
        keys: &[BoundExpr],
        calls: impl IntoIterator<Item = &'a AggCall>,
        is_default_acl: impl Fn(Oid) -> bool,
    ) -> Option<Self> {
        let [key] = keys else { return None };
        let ExprKind::InputRef(slot) = key.kind else { return None };
        let key_kind = match key.ty.oid {
            oids::INT4 if key.collation == 0 => HashKeyKind::Int4,
            oids::INT8 if key.collation == 0 => HashKeyKind::Int8,
            oids::FLOAT8 if key.collation == 0 => HashKeyKind::Float8,
            oids::TEXT if is_deterministic_text_collation(env, key.collation) => HashKeyKind::Text,
            _ => return None,
        };
        let aggs: Vec<_> = calls.into_iter().map(|c| is_default_acl(c.agg).then(|| FastScalarAgg::from_call(c)).flatten()).collect::<Option<_>>()?;
        (!aggs.is_empty()).then_some(Self { key_col: slot as usize, key_kind, aggs })
    }

    /// Minimum memory budget (bytes) required to run even a single group in memory.
    #[inline]
    pub fn min_mem_bytes(&self) -> usize { 64 + self.aggs.len() * 32 }
}

enum KeyTable {
    Int4(HashMap<i32, usize, FastBuildHasher>, Vec<Option<i32>>, Option<usize>),
    Int8(HashMap<i64, usize, FastBuildHasher>, Vec<Option<i64>>, Option<usize>),
    Float8(HashMap<u64, usize, FastBuildHasher>, Vec<Option<f64>>, Option<usize>),
    Text(HashMap<String, usize, FastBuildHasher>, Vec<Option<String>>, Option<usize>),
}

impl KeyTable {
    fn new(kind: HashKeyKind) -> Self {
        match kind {
            HashKeyKind::Int4 => Self::Int4(HashMap::default(), Vec::new(), None),
            HashKeyKind::Int8 => Self::Int8(HashMap::default(), Vec::new(), None),
            HashKeyKind::Float8 => Self::Float8(HashMap::default(), Vec::new(), None),
            HashKeyKind::Text => Self::Text(HashMap::default(), Vec::new(), None),
        }
    }
    #[inline]
    fn len(&self) -> usize {
        match self { Self::Int4(_, k, _) => k.len(), Self::Int8(_, k, _) => k.len(), Self::Float8(_, k, _) => k.len(), Self::Text(_, k, _) => k.len() }
    }
    fn key_datum(&self, gi: usize) -> Datum {
        match self {
            Self::Int4(_, k, _) => k[gi].map_or(Datum::Null, Datum::Int4),
            Self::Int8(_, k, _) => k[gi].map_or(Datum::Null, Datum::Int8),
            Self::Float8(_, k, _) => k[gi].map_or(Datum::Null, Datum::Float8),
            Self::Text(_, k, _) => k[gi].as_ref().map_or(Datum::Null, |s| Datum::Text(s.clone())),
        }
    }
}

#[inline]
fn for_col_i4(rows: &[Row], gids: &[usize], col: usize, sp: bool, mut f: impl FnMut(usize, i32)) -> Result<()> {
    for (row, &gi) in rows.iter().zip(gids) {
        if sp && gi == usize::MAX { continue; }
        match row.get(col) { Some(Datum::Int4(v)) => f(gi, *v), Some(Datum::Null) | None => {}, Some(o) => return Err(PgError::internal(format!("expected Int4, got {o:?}"))) }
    }
    Ok(())
}
#[inline]
fn for_col_i8(rows: &[Row], gids: &[usize], col: usize, sp: bool, mut f: impl FnMut(usize, i64) -> Result<()>) -> Result<()> {
    for (row, &gi) in rows.iter().zip(gids) {
        if sp && gi == usize::MAX { continue; }
        match row.get(col) { Some(Datum::Int8(v)) => f(gi, *v)?, Some(Datum::Null) | None => {}, Some(o) => return Err(PgError::internal(format!("expected Int8, got {o:?}"))) }
    }
    Ok(())
}
#[inline]
fn for_col_f8(rows: &[Row], gids: &[usize], col: usize, sp: bool, mut f: impl FnMut(usize, f64) -> Result<()>) -> Result<()> {
    for (row, &gi) in rows.iter().zip(gids) {
        if sp && gi == usize::MAX { continue; }
        match row.get(col) { Some(Datum::Float8(v)) => f(gi, *v)?, Some(Datum::Null) | None => {}, Some(o) => return Err(PgError::internal(format!("expected Float8, got {o:?}"))) }
    }
    Ok(())
}

/// Column-oriented (SoA) unboxed accumulators: one variant dispatch per 128-row batch.
enum ColumnAcc {
    Count(Vec<i64>),
    SumInt4 { sum: Vec<i128>, has: Vec<bool> },
    SumInt8 { sum: Vec<i128>, has: Vec<bool>, ov: Vec<Option<Box<Numeric>>> },
    SumFloat8(Vec<Option<f64>>),
    MinInt4(Vec<Option<i32>>),
    MaxInt4(Vec<Option<i32>>),
    MinInt8(Vec<Option<i64>>),
    MaxInt8(Vec<Option<i64>>),
    MinFloat8(Vec<Option<f64>>),
    MaxFloat8(Vec<Option<f64>>),
    AvgInt { sum: Vec<i128>, n: Vec<i64>, ov: Vec<Option<Box<Numeric>>> },
    AvgFloat8 { n: Vec<i64>, sx: Vec<f64>, sxx: Vec<f64> },
}

impl ColumnAcc {
    fn new(spec: FastScalarAgg) -> Self {
        match spec {
            FastScalarAgg::CountStar | FastScalarAgg::CountCol(_) => Self::Count(Vec::new()),
            FastScalarAgg::SumInt4(_) => Self::SumInt4 { sum: Vec::new(), has: Vec::new() },
            FastScalarAgg::SumInt8(_) => Self::SumInt8 { sum: Vec::new(), has: Vec::new(), ov: Vec::new() },
            FastScalarAgg::SumFloat8(_) => Self::SumFloat8(Vec::new()),
            FastScalarAgg::MinInt4(_) => Self::MinInt4(Vec::new()),
            FastScalarAgg::MaxInt4(_) => Self::MaxInt4(Vec::new()),
            FastScalarAgg::MinInt8(_) => Self::MinInt8(Vec::new()),
            FastScalarAgg::MaxInt8(_) => Self::MaxInt8(Vec::new()),
            FastScalarAgg::MinFloat8(_) => Self::MinFloat8(Vec::new()),
            FastScalarAgg::MaxFloat8(_) => Self::MaxFloat8(Vec::new()),
            FastScalarAgg::AvgInt4(_) | FastScalarAgg::AvgInt8(_) => Self::AvgInt { sum: Vec::new(), n: Vec::new(), ov: Vec::new() },
            FastScalarAgg::AvgFloat8(_) => Self::AvgFloat8 { n: Vec::new(), sx: Vec::new(), sxx: Vec::new() },
        }
    }
    #[inline]
    fn push_group(&mut self) {
        match self {
            Self::Count(v) => v.push(0),
            Self::SumInt4 { sum, has } => { sum.push(0); has.push(false); }
            Self::SumInt8 { sum, has, ov } => { sum.push(0); has.push(false); ov.push(None); }
            Self::SumFloat8(v) | Self::MinFloat8(v) | Self::MaxFloat8(v) => v.push(None),
            Self::MinInt4(v) | Self::MaxInt4(v) => v.push(None),
            Self::MinInt8(v) | Self::MaxInt8(v) => v.push(None),
            Self::AvgInt { sum, n, ov } => { sum.push(0); n.push(0); ov.push(None); }
            Self::AvgFloat8 { n, sx, sxx } => { n.push(0); sx.push(0.0); sxx.push(0.0); }
        }
    }
    #[inline]
    fn step_batch(&mut self, spec: FastScalarAgg, rows: &[Row], gids: &[usize], sp: bool) -> Result<()> {
        match (spec, self) {
            (FastScalarAgg::CountStar, Self::Count(c)) => {
                for &gi in gids { if !sp || gi != usize::MAX { c[gi] += 1; } } Ok(())
            }
            (FastScalarAgg::CountCol(col), Self::Count(c)) => {
                for (r, &gi) in rows.iter().zip(gids) { if (!sp || gi != usize::MAX) && r.get(col).is_some_and(|d| !d.is_null()) { c[gi] += 1; } } Ok(())
            }
            (FastScalarAgg::SumInt4(col), Self::SumInt4 { sum, has }) => for_col_i4(rows, gids, col, sp, |gi, v| { sum[gi] += i128::from(v); has[gi] = true; }),
            (FastScalarAgg::AvgInt4(col), Self::AvgInt { sum, n, .. }) => for_col_i4(rows, gids, col, sp, |gi, v| { sum[gi] += i128::from(v); n[gi] += 1; }),
            (FastScalarAgg::MinInt4(col), Self::MinInt4(cur)) => for_col_i4(rows, gids, col, sp, |gi, v| if cur[gi].is_none_or(|x| v <= x) { cur[gi] = Some(v); }),
            (FastScalarAgg::MaxInt4(col), Self::MaxInt4(cur)) => for_col_i4(rows, gids, col, sp, |gi, v| if cur[gi].is_none_or(|x| v >= x) { cur[gi] = Some(v); }),
            (FastScalarAgg::SumInt8(col), Self::SumInt8 { sum, has, ov }) => for_col_i8(rows, gids, col, sp, |gi, v| { has[gi] = true; add_int8_exact(&mut sum[gi], &mut ov[gi], v) }),
            (FastScalarAgg::AvgInt8(col), Self::AvgInt { sum, n, ov }) => for_col_i8(rows, gids, col, sp, |gi, v| { n[gi] += 1; add_int8_exact(&mut sum[gi], &mut ov[gi], v) }),
            (FastScalarAgg::MinInt8(col), Self::MinInt8(cur)) => for_col_i8(rows, gids, col, sp, |gi, v| { if cur[gi].is_none_or(|x| v <= x) { cur[gi] = Some(v); } Ok(()) }),
            (FastScalarAgg::MaxInt8(col), Self::MaxInt8(cur)) => for_col_i8(rows, gids, col, sp, |gi, v| { if cur[gi].is_none_or(|x| v >= x) { cur[gi] = Some(v); } Ok(()) }),
            (FastScalarAgg::SumFloat8(col), Self::SumFloat8(cur)) => for_col_f8(rows, gids, col, sp, |gi, v| step_float8_sum(&mut cur[gi], v)),
            (FastScalarAgg::AvgFloat8(col), Self::AvgFloat8 { n, sx, sxx }) => for_col_f8(rows, gids, col, sp, |gi, v| step_float8_avg(&mut n[gi], &mut sx[gi], &mut sxx[gi], v)),
            // PG `float8smaller`/`float8larger`: NaN sorts highest; ties take the newer value.
            (FastScalarAgg::MinFloat8(col), Self::MinFloat8(cur)) => for_col_f8(rows, gids, col, sp, |gi, v| {
                if match cur[gi] { None => true, Some(c) => if v.is_nan() { c.is_nan() } else { c.is_nan() || v <= c } } { cur[gi] = Some(v); }
                Ok(())
            }),
            (FastScalarAgg::MaxFloat8(col), Self::MaxFloat8(cur)) => for_col_f8(rows, gids, col, sp, |gi, v| {
                if cur[gi].is_none_or(|c| v.is_nan() || (!c.is_nan() && v >= c)) { cur[gi] = Some(v); }
                Ok(())
            }),
            _ => Err(PgError::internal("mismatched fast hash aggregate spec and column state")),
        }
    }
    fn finalize(&self, gi: usize) -> Result<Datum> {
        match self {
            Self::Count(c) => Ok(Datum::Int8(c[gi])),
            Self::SumInt4 { sum, has } if !has[gi] => Ok(Datum::Null),
            Self::SumInt4 { sum, .. } => i64::try_from(sum[gi]).map(Datum::Int8).map_err(|_| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")),
            Self::SumInt8 { has, .. } if !has[gi] => Ok(Datum::Null),
            Self::SumInt8 { sum, ov, .. } => Ok(Datum::Numeric(ov[gi].as_deref().map_or_else(|| Numeric::from_i128(sum[gi]), Clone::clone))),
            Self::SumFloat8(c) | Self::MinFloat8(c) | Self::MaxFloat8(c) => Ok(c[gi].map_or(Datum::Null, Datum::Float8)),
            Self::MinInt4(c) | Self::MaxInt4(c) => Ok(c[gi].map_or(Datum::Null, Datum::Int4)),
            Self::MinInt8(c) | Self::MaxInt8(c) => Ok(c[gi].map_or(Datum::Null, Datum::Int8)),
            Self::AvgInt { n, .. } if n[gi] == 0 => Ok(Datum::Null),
            Self::AvgInt { sum, n, ov } => {
                let num = ov[gi].as_deref().map_or_else(|| Cow::Owned(Numeric::from_i128(sum[gi])), Cow::Borrowed);
                Ok(Datum::Numeric(arith::div(&num, &Numeric::from_i64(n[gi]))?))
            }
            Self::AvgFloat8 { n, sx, .. } => Ok(if n[gi] == 0 { Datum::Null } else { Datum::Float8(sx[gi] / n[gi] as f64) }),
        }
    }
}

/// Spill and group-order callbacks passed by `node_agg::AggregateOp`.
pub(crate) type NewGroupHook<'a> = &'a mut dyn FnMut(&mut Executor, usize, &Datum) -> Result<()>;
pub(crate) type SpillHook<'a> = &'a mut dyn FnMut(u32, &Row, usize, usize) -> Result<usize>;

pub(crate) struct FastHashHooks<'a> {
    pub mem_limit: usize,
    pub on_new_group: Option<NewGroupHook<'a>>,
    pub on_spill: Option<SpillHook<'a>>,
}

/// Output of [`run_fast_hash_agg`].
pub(crate) struct FastHashOutput { pub rows: Vec<Row>, pub spilled: bool, pub peak_mem_bytes: usize }

struct HashRunCtx<'a, 'h, 'e1, 'e2, 'e3> {
    accs: &'a mut [ColumnAcc],
    ex: &'a mut Executor<'e1, 'e2, 'e3>,
    hooks: &'a mut FastHashHooks<'h>,
    base_bytes: usize,
    est_bytes: usize,
    peak_mem: usize,
    spill_mode: bool,
}

impl HashRunCtx<'_, '_, '_, '_, '_> {
    fn alloc_or_spill(&mut self, ngroups: usize, row: &Row, kd: Datum, hash: u32, extra: usize) -> Result<usize> {
        if !self.spill_mode && ngroups > 0 && self.est_bytes > self.hooks.mem_limit && self.hooks.on_spill.is_some() {
            self.spill_mode = true;
        }
        if self.spill_mode {
            if let Some(sink) = self.hooks.on_spill.as_mut() { self.hooks.mem_limit = sink(hash, row, ngroups, self.est_bytes)?; }
            return Ok(usize::MAX);
        }
        for acc in self.accs.iter_mut() { acc.push_group(); }
        if let Some(hook) = self.hooks.on_new_group.as_mut() { hook(self.ex, ngroups, &kd)?; }
        self.est_bytes = self.est_bytes.saturating_add(self.base_bytes + extra);
        self.peak_mem = self.peak_mem.max(self.est_bytes);
        Ok(ngroups)
    }
}

#[inline]
fn resolve_copy<K: Copy + Eq + Hash, R: Copy>(
    ctx: &mut HashRunCtx<'_, '_, '_, '_, '_>,
    map: &mut HashMap<K, usize, FastBuildHasher>,
    keys: &mut Vec<Option<R>>,
    null_g: &mut Option<usize>,
    row: &Row,
    val: Option<(K, R, Datum, u32)>,
) -> Result<usize> {
    match val {
        Some((k, rep, kd, h)) => {
            if let Some(&gi) = map.get(&k) { return Ok(gi); }
            let gi = ctx.alloc_or_spill(keys.len(), row, kd, h, 0)?;
            if gi != usize::MAX { keys.push(Some(rep)); map.insert(k, gi); }
            Ok(gi)
        }
        None => {
            if let Some(gi) = *null_g { return Ok(gi); }
            let gi = ctx.alloc_or_spill(keys.len(), row, Datum::Null, hash_bytes_u32(&[]), 0)?;
            if gi != usize::MAX { keys.push(None); *null_g = Some(gi); }
            Ok(gi)
        }
    }
}

#[inline]
fn resolve_row(ctx: &mut HashRunCtx<'_, '_, '_, '_, '_>, table: &mut KeyTable, row: &Row, col: usize) -> Result<usize> {
    let d = row.get(col);
    match table {
        KeyTable::Int4(m, k, ng) => match d {
            Some(Datum::Int4(v)) => resolve_copy(ctx, m, k, ng, row, Some((*v, *v, Datum::Int4(*v), hash_bytes_u32(&v.to_le_bytes())))),
            Some(Datum::Null) | None => resolve_copy(ctx, m, k, ng, row, None),
            Some(o) => Err(PgError::internal(format!("expected Int4 group key, got {o:?}"))),
        },
        KeyTable::Int8(m, k, ng) => match d {
            Some(Datum::Int8(v)) => resolve_copy(ctx, m, k, ng, row, Some((*v, *v, Datum::Int8(*v), hash_bytes_u32(&v.to_le_bytes())))),
            Some(Datum::Null) | None => resolve_copy(ctx, m, k, ng, row, None),
            Some(o) => Err(PgError::internal(format!("expected Int8 group key, got {o:?}"))),
        },
        KeyTable::Float8(m, k, ng) => match d {
            Some(Datum::Float8(v)) => { let b = canonical_float8_bits(*v); resolve_copy(ctx, m, k, ng, row, Some((b, *v, Datum::Float8(*v), hash_bytes_u32(&b.to_le_bytes())))) }
            Some(Datum::Null) | None => resolve_copy(ctx, m, k, ng, row, None),
            Some(o) => Err(PgError::internal(format!("expected Float8 group key, got {o:?}"))),
        },
        KeyTable::Text(m, k, ng) => match d {
            Some(Datum::Text(s)) => {
                if let Some(&gi) = m.get(s.as_str()) { return Ok(gi); }
                let gi = ctx.alloc_or_spill(k.len(), row, Datum::Text(s.clone()), hash_bytes_u32(s.as_bytes()), s.len() + 24)?;
                if gi != usize::MAX { k.push(Some(s.clone())); m.insert(s.clone(), gi); }
                Ok(gi)
            }
            Some(Datum::Null) | None => {
                if let Some(gi) = *ng { return Ok(gi); }
                let gi = ctx.alloc_or_spill(k.len(), row, Datum::Null, hash_bytes_u32(&[]), 0)?;
                if gi != usize::MAX { k.push(None); *ng = Some(gi); }
                Ok(gi)
            }
            Some(o) => Err(PgError::internal(format!("expected Text group key, got {o:?}"))),
        },
    }
}

/// Execute a compiled [`FastHashPlan`] in 128-row batches over `input`.
/// Returns `Ok(None)` without consuming any rows when ineligible or `mem_limit` is too small.
pub(crate) fn try_fast_hash_agg<'a>(
    input: &mut dyn RowSource,
    ex: &mut Executor,
    keys: &[BoundExpr],
    calls: impl IntoIterator<Item = &'a AggCall>,
    ticks: &mut u32,
    hooks: &mut FastHashHooks<'_>,
) -> Result<Option<FastHashOutput>> {
    let snap = ex.se().env.snapshot();
    let Some(plan) = FastHashPlan::compile(&ex.se().env, keys, calls, |oid| snap.builtin_routine_acl(oid).is_none()) else {
        return Ok(None);
    };
    run_fast_hash_agg(input, ex, &plan, ticks, hooks)
}

/// Execute a compiled [`FastHashPlan`] in 128-row batches over `input`.
/// Returns `Ok(None)` without consuming any rows when `hooks.mem_limit < plan.min_mem_bytes()`.
pub(crate) fn run_fast_hash_agg(
    input: &mut dyn RowSource,
    ex: &mut Executor,
    plan: &FastHashPlan,
    ticks: &mut u32,
    hooks: &mut FastHashHooks<'_>,
) -> Result<Option<FastHashOutput>> {
    if hooks.mem_limit < plan.min_mem_bytes() { return Ok(None); }
    let mut table = KeyTable::new(plan.key_kind);
    let mut accs: Vec<ColumnAcc> = plan.aggs.iter().copied().map(ColumnAcc::new).collect();
    let mut batch = RowBatch::new();
    let mut gids = [0usize; BATCH_SIZE];
    let mut ctx = HashRunCtx {
        accs: &mut accs, ex, hooks, base_bytes: 48 + plan.aggs.len() * 32,
        est_bytes: 0, peak_mem: 0, spill_mode: false,
    };
    loop {
        let n = batch.fill(input, ctx.ex)?;
        if n == 0 { break; }
        *ticks = ticks.wrapping_add(n as u32);
        ctx.ex.check_interrupts()?;
        let rows = batch.as_slice();
        let mut batch_spilled = false;
        for (i, row) in rows.iter().enumerate() {
            let gi = resolve_row(&mut ctx, &mut table, row, plan.key_col)?;
            if gi == usize::MAX { batch_spilled = true; }
            gids[i] = gi;
        }
        for (spec, acc) in plan.aggs.iter().copied().zip(ctx.accs.iter_mut()) {
            acc.step_batch(spec, rows, &gids[..n], batch_spilled)?;
        }
    }
    let (spilled, peak_mem_bytes, ngroups) = (ctx.spill_mode, ctx.peak_mem, table.len());
    let mut out = Vec::with_capacity(ngroups);
    for gi in 0..ngroups {
        let mut row = Vec::with_capacity(1 + plan.aggs.len());
        row.push(table.key_datum(gi));
        for acc in &accs { row.push(acc.finalize(gi)?); }
        out.push(row);
    }
    Ok(Some(FastHashOutput { rows: out, spilled, peak_mem_bytes }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Instant;
    use pgarbor_plan::plan::SortKeySpec;
    use pgarbor_types::agg::{make_aggregate, AggSpec, AggState};
    use pgarbor_types::TypeId;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::eval_call::with_collated_ctx;
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    struct SliceSource<'a> { rows: &'a [Row], pos: usize }
    impl RowSource for SliceSource<'_> {
        fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
            let mut r = Row::new(); Ok(self.next_into(ex, &mut r)?.then_some(r))
        }
        fn next_into(&mut self, _ex: &mut Executor, out: &mut Row) -> Result<bool> {
            let Some(src) = self.rows.get(self.pos) else { return Ok(false) };
            self.pos += 1; out.clear(); out.extend_from_slice(src); Ok(true)
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> { self.pos = 0; Ok(()) }
    }
    fn src(rows: &[Row]) -> SliceSource<'_> { SliceSource { rows, pos: 0 } }
    fn ty(oid: Oid) -> TypeId { TypeId { oid, typmod: -1 } }
    fn agg(oid: Oid, name: &str, col: u32, a: Oid, r: Oid) -> AggCall {
        AggCall { agg: oid, name: name.into(), args: vec![BoundExpr::input_ref(col, ty(a))], direct_args: Vec::new(),
            distinct: false, filter: None, order_by: Vec::new(), star: false, result_type: ty(r), arg_types: vec![ty(a)] }
    }
    fn cstar() -> AggCall { AggCall { star: true, args: Vec::new(), arg_types: Vec::new(), ..agg(2803, "count", 0, oids::INT8, oids::INT8) } }
    fn all_aggs() -> Vec<AggCall> {
        vec![cstar(), agg(2147, "count", 1, oids::INT4, oids::INT8),
            agg(2108, "sum", 1, oids::INT4, oids::INT8), agg(2101, "avg", 1, oids::INT4, oids::NUMERIC),
            agg(2132, "min", 1, oids::INT4, oids::INT4), agg(2116, "max", 1, oids::INT4, oids::INT4),
            agg(2107, "sum", 2, oids::INT8, oids::NUMERIC), agg(2100, "avg", 2, oids::INT8, oids::NUMERIC),
            agg(2131, "min", 2, oids::INT8, oids::INT8), agg(2115, "max", 2, oids::INT8, oids::INT8),
            agg(2111, "sum", 3, oids::FLOAT8, oids::FLOAT8), agg(2105, "avg", 3, oids::FLOAT8, oids::FLOAT8),
            agg(2136, "min", 3, oids::FLOAT8, oids::FLOAT8), agg(2120, "max", 3, oids::FLOAT8, oids::FLOAT8)]
    }
    fn try_run(input: &mut dyn RowSource, ex: &mut Executor, keys: &[BoundExpr], calls: &[AggCall], mem: usize) -> Result<Option<Vec<Row>>> {
        let mut hooks = FastHashHooks { mem_limit: mem, on_new_group: None, on_spill: None };
        Ok(try_fast_hash_agg(input, ex, keys, calls, &mut 0, &mut hooks)?.map(|o| o.rows))
    }
    fn with_ex<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let (guc, svc, rng) = (NoGuc, NoServices, Cell::new(7u128));
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let (mut txn, mut rt) = (MemTxn::new(), Runtime::default());
        let mut cx = ExecContext::new(&mut txn, se);
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }
    fn kcanon(d: &Datum) -> String {
        match d {
            Datum::Null => "NULL".into(), Datum::Int4(v) => format!("I4:{v}"), Datum::Int8(v) => format!("I8:{v}"),
            Datum::Float8(v) => format!("F8:{}", canonical_float8_bits(*v)), Datum::Text(s) => format!("T:{s}"), o => panic!("{o:?}"),
        }
    }
    fn deq(a: &Datum, b: &Datum) -> bool {
        match (a, b) {
            (Datum::Null, Datum::Null) => true, (Datum::Int4(x), Datum::Int4(y)) => x == y,
            (Datum::Int8(x), Datum::Int8(y)) => x == y, (Datum::Float8(x), Datum::Float8(y)) => x.to_bits() == y.to_bits(),
            (Datum::Numeric(x), Datum::Numeric(y)) => x.pg_cmp(y) == std::cmp::Ordering::Equal,
            (Datum::Text(x), Datum::Text(y)) => x == y, _ => false,
        }
    }
    fn ref_grouped(ex: &Executor, calls: &[AggCall], rows: &[Row]) -> Result<HashMap<String, Row>> {
        let mut groups: HashMap<String, (Datum, Vec<Box<dyn AggState>>)> = HashMap::new();
        for row in rows {
            let k = row[0].clone();
            let e = groups.entry(kcanon(&k)).or_insert_with(|| (k, calls.iter().map(|c| {
                let spec = AggSpec { agg_oid: c.agg, arg_types: c.arg_types.clone(), result_type: c.result_type, direct_args: Vec::new(), sort_orders: Vec::new() };
                with_collated_ctx(ex.cx, 0, &c.arg_types, c.result_type, |fc| make_aggregate(&spec, fc)).expect("agg")
            }).collect()));
            for (c, s) in calls.iter().zip(e.1.iter_mut()) {
                with_collated_ctx(ex.cx, 0, &c.arg_types, c.result_type, |fc| {
                    if c.star { s.transition(&[], fc) } else if let ExprKind::InputRef(slot) = c.args[0].kind { s.transition(&[row[slot as usize].clone()], fc) } else { Ok(()) }
                })?;
            }
        }
        groups.into_iter().map(|(ck, (k, st))| {
            let mut r = vec![k];
            for (c, s) in calls.iter().zip(st.iter()) { r.push(with_collated_ctx(ex.cx, 0, &c.arg_types, c.result_type, |fc| s.finalize(fc))?); }
            Ok((ck, r))
        }).collect()
    }
    fn assert_eqv(key: BoundExpr, calls: &[AggCall], rows: &[Row]) {
        with_ex(|ex| {
            let exp = ref_grouped(ex, calls, rows)?;
            let mut s = src(rows);
            let got = try_run(&mut s, ex, &[key], calls, 16 << 20)?.expect("fast");
            assert_eq!((got.len(), s.pos), (exp.len(), rows.len()));
            for r in &got {
                let e = &exp[&kcanon(&r[0])];
                for (i, (g, w)) in r.iter().zip(e.iter()).enumerate() { assert!(deq(g, w), "col {i}: {g:?} != {w:?}"); }
            }
            Ok(())
        }).expect("equiv");
    }

    #[test]
    fn parity_empty_null_keys_and_all_key_types() {
        let calls = all_aggs();
        for k in [
            BoundExpr::input_ref(0, ty(oids::INT4)), BoundExpr::input_ref(0, ty(oids::INT8)), BoundExpr::input_ref(0, ty(oids::FLOAT8)),
            BoundExpr { collation: oids::C_COLLATION, ..BoundExpr::input_ref(0, ty(oids::TEXT)) },
            BoundExpr { collation: oids::DEFAULT_COLLATION, ..BoundExpr::input_ref(0, ty(oids::TEXT)) },
        ] { assert_eqv(k, &calls, &[]); }
        let i4 = vec![
            vec![Datum::Null, Datum::Int4(10), Datum::Int8(100), Datum::Float8(1.5)],
            vec![Datum::Null, Datum::Null, Datum::Int8(200), Datum::Float8(2.5)],
            vec![Datum::Int4(0), Datum::Int4(i32::MAX), Datum::Int8(i64::MAX), Datum::Float8(-0.0)],
            vec![Datum::Int4(0), Datum::Int4(i32::MAX), Datum::Int8(i64::MAX), Datum::Float8(0.0)],
            vec![Datum::Int4(1), Datum::Int4(i32::MIN), Datum::Int8(i64::MIN), Datum::Float8(f64::INFINITY)],
            vec![Datum::Int4(1), Datum::Int4(i32::MAX), Datum::Int8(i64::MIN), Datum::Float8(f64::NEG_INFINITY)],
        ];
        assert_eqv(BoundExpr::input_ref(0, ty(oids::INT4)), &calls, &i4);
        let i8: Vec<Row> = i4.iter().map(|r| { let mut c = r.clone(); if let Datum::Int4(v) = c[0] { c[0] = Datum::Int8(i64::from(v) * 1_000_000_000_000); } c }).collect();
        assert_eqv(BoundExpr::input_ref(0, ty(oids::INT8)), &calls, &i8);
        let txt = vec![
            vec![Datum::Null, Datum::Int4(1), Datum::Int8(1), Datum::Float8(1.0)],
            vec![Datum::Text("".into()), Datum::Int4(2), Datum::Int8(2), Datum::Float8(2.0)],
            vec![Datum::Text("alpha".into()), Datum::Int4(3), Datum::Int8(3), Datum::Float8(3.0)],
            vec![Datum::Text("ALPHA".into()), Datum::Int4(4), Datum::Int8(4), Datum::Float8(4.0)],
            vec![Datum::Text("alpha".into()), Datum::Int4(5), Datum::Int8(5), Datum::Float8(5.0)],
        ];
        assert_eqv(BoundExpr { collation: oids::C_COLLATION, ..BoundExpr::input_ref(0, ty(oids::TEXT)) }, &calls, &txt);
    }

    #[test]
    fn parity_float8_nan_equality_negzero_inf_and_int_overflow() {
        let calls = all_aggs();
        let rows = vec![
            vec![Datum::Float8(f64::NAN), Datum::Int4(1), Datum::Int8(i64::MAX), Datum::Float8(f64::NAN)],
            vec![Datum::Float8(f64::from_bits(0x7ff8_0000_0000_0042)), Datum::Int4(2), Datum::Int8(i64::MAX), Datum::Float8(1.0)],
            vec![Datum::Float8(-0.0), Datum::Int4(3), Datum::Int8(i64::MAX), Datum::Float8(-0.0)],
            vec![Datum::Float8(0.0), Datum::Int4(4), Datum::Int8(i64::MAX), Datum::Float8(0.0)],
            vec![Datum::Float8(f64::INFINITY), Datum::Int4(5), Datum::Int8(1), Datum::Float8(f64::INFINITY)],
            vec![Datum::Float8(f64::NEG_INFINITY), Datum::Int4(6), Datum::Int8(1), Datum::Float8(f64::NEG_INFINITY)],
            vec![Datum::Null, Datum::Int4(7), Datum::Int8(1), Datum::Float8(10.0)],
        ];
        assert_eqv(BoundExpr::input_ref(0, ty(oids::FLOAT8)), &calls, &rows);
        for len in [1usize, 127, 128, 129, 300] {
            let b: Vec<Row> = (0..len).map(|i| vec![Datum::Int4((i % 7) as i32), Datum::Int4(i as i32), Datum::Int8(i as i64 * 1000), Datum::Float8(i as f64 * 0.5)]).collect();
            assert_eqv(BoundExpr::input_ref(0, ty(oids::INT4)), &calls, &b);
        }
        with_ex(|ex| {
            let big = vec![vec![Datum::Int4(1), Datum::Int8(i64::MAX)]; 3];
            let got = try_run(&mut src(&big), ex, &[BoundExpr::input_ref(0, ty(oids::INT4))], &[agg(2107, "sum", 1, oids::INT8, oids::NUMERIC)], 16 << 20)?.expect("fast");
            assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Numeric(Numeric::from_i128(i128::from(i64::MAX) * 3))]]);
            let mut s4 = ColumnAcc::SumInt4 { sum: vec![i128::from(i64::MAX) + 1], has: vec![true] };
            assert_eq!(s4.finalize(0).unwrap_err().sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
            s4 = ColumnAcc::SumInt4 { sum: vec![i128::from(i32::MAX) * 3], has: vec![true] };
            assert_eq!(s4.finalize(0)?, Datum::Int8(6_442_450_941));
            let mut a8 = ColumnAcc::AvgInt { sum: vec![i128::MAX], n: vec![1], ov: vec![None] };
            a8.step_batch(FastScalarAgg::AvgInt8(1), &[vec![Datum::Int4(1), Datum::Int8(10)]], &[0], false)?;
            assert_eq!(a8.finalize(0)?, Datum::Numeric(arith::div(&arith::add(&Numeric::from_i128(i128::MAX), &Numeric::from_i64(10))?, &Numeric::from_i64(2))?));
            Ok(())
        }).expect("overflow promotion");
    }

    #[test]
    fn bailout_nondeterministic_collation_ineligible_and_work_mem() {
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().expect("boot");
        let def = |k: &str, v: &str| pgarbor_catalog::ddl::ext_spec::DefItem {
            name: k.into(), value: Some(pgarbor_catalog::ddl::ext_spec::DefVal::Str(v.into())), pos: None, arg_pos: None,
        };
        let mut ci_oid = 0;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            ci_oid = t.create_collation(false, &pgarbor_catalog::ddl::ext_spec::QName::new(None, "ci"), None,
                &[def("provider", "icu"), def("locale", "und-u-ks-level2"), def("deterministic", "false")])?.expect("ci");
            Ok(())
        }).expect("create collation");
        let (guc, svc, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let (mut txn, mut rt) = (MemTxn::new(), Runtime::default());
        let mut cx = ExecContext::new(&mut txn, se);
        let mut ex = Executor::new(&mut rt, &mut cx);
        let ci_rows = [vec![Datum::Text("a".into()), Datum::Int4(1)]];
        let mut s = src(&ci_rows);
        let ci_key = BoundExpr { collation: ci_oid, ..BoundExpr::input_ref(0, ty(oids::TEXT)) };
        assert!(try_run(&mut s, &mut ex, &[ci_key], &[cstar()], 16 << 20).unwrap().is_none() && s.pos == 0);

        let i4: Vec<Row> = (0..500i32).map(|i| vec![Datum::Int4(i), Datum::Int4(1)]).collect();
        let i4_key = BoundExpr::input_ref(0, ty(oids::INT4));
        let mut s2 = src(&i4);
        assert!(try_run(&mut s2, &mut ex, &[i4_key.clone()], &[cstar(), agg(2108, "sum", 1, oids::INT4, oids::INT8)], 32).unwrap().is_none() && s2.pos == 0);

        let mut spilled = Vec::new();
        let plan = FastHashPlan::compile(&ex.se().env, &[i4_key.clone()], &[cstar()], |_| true).expect("plan");
        let mut cb = |h: u32, r: &Row, _ng: usize, _eb: usize| { spilled.push((h, r.clone())); Ok(512) };
        let mut hooks = FastHashHooks { mem_limit: 512, on_new_group: None, on_spill: Some(&mut cb) };
        let res = run_fast_hash_agg(&mut src(&i4), &mut ex, &plan, &mut 0, &mut hooks).unwrap().expect("ran");
        let in_mem: i64 = res.rows.iter().map(|r| match r[1] { Datum::Int8(n) => n, _ => 0 }).sum();
        assert!(res.spilled && in_mem as usize + spilled.len() == i4.len());

        let mut d = agg(2108, "sum", 1, oids::INT4, oids::INT8); d.distinct = true;
        let mut f = agg(2108, "sum", 1, oids::INT4, oids::INT8); f.filter = Some(BoundExpr::input_ref(0, ty(oids::BOOL)));
        let mut o = agg(2108, "sum", 1, oids::INT4, oids::INT8);
        o.order_by.push(SortKeySpec { expr: BoundExpr::input_ref(1, ty(oids::INT4)), descending: false, nulls_first: false, collation: 0, using_op: None });
        for c in [d, f, o] {
            let mut sc = src(&i4);
            assert!(try_run(&mut sc, &mut ex, &[i4_key.clone()], &[c], 16 << 20).unwrap().is_none() && sc.pos == 0);
        }
        assert!(FastHashPlan::compile(&ex.se().env, &[i4_key], &[cstar()], |_| false).is_none());
    }

    #[test]
    fn bench_100k_rows_100_groups_debug() {
        let rows: Vec<Row> = (0..100_000i32).map(|i| vec![Datum::Int4(i % 100), Datum::Int4(i), Datum::Int8(i64::from(i)), Datum::Float8(f64::from(i) * 0.25)]).collect();
        let calls = [cstar(), agg(2108, "sum", 1, oids::INT4, oids::INT8), agg(2107, "sum", 2, oids::INT8, oids::NUMERIC), agg(2105, "avg", 3, oids::FLOAT8, oids::FLOAT8)];
        with_ex(|ex| {
            let t0 = Instant::now(); let exp = ref_grouped(ex, &calls, &rows)?; let ref_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let t1 = Instant::now(); let got = try_run(&mut src(&rows), ex, &[BoundExpr::input_ref(0, ty(oids::INT4))], &calls, 16 << 20)?.expect("fast"); let fast_ms = t1.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(got.len(), 100);
            for r in &got { for (g, w) in r.iter().zip(exp[&kcanon(&r[0])].iter()) { assert!(deq(g, w)); } }
            eprintln!("100k-row / 100-group hash agg (debug unoptimized): ref={ref_ms:.2}ms batched={fast_ms:.2}ms");
            Ok(())
        }).expect("100k bench");
    }
}
