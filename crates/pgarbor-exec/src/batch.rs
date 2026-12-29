//! Vectorized 128-row batch pull helper and specialized scalar aggregate fast path.
//!
//! Pulls rows from any [`RowSource`] into a reusable [`RowBatch`] of up to [`BATCH_SIZE`] rows
//! without per-row `Vec<Datum>` reallocations, checking interrupts once per batch, and runs tight
//! column-oriented loops over unboxed scalar accumulators with exact PostgreSQL 18.7 semantics.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_plan::plan::AggCall;
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::catalog_data::builtin_aggregate;
use pgarbor_types::numeric::{arith, Numeric};
use pgarbor_types::{oids, Datum};

use crate::runtime::{Executor, Row, RowSource};

/// Maximum number of rows held in a single [`RowBatch`].
pub const BATCH_SIZE: usize = 128;

/// Reusable batch buffer of up to [`BATCH_SIZE`] rows.
pub struct RowBatch {
    rows: Vec<Row>,
    len: usize,
}

impl Default for RowBatch {
    fn default() -> Self {
        Self::new()
    }
}

impl RowBatch {
    /// Create an empty batch pre-sized for [`BATCH_SIZE`] row slots.
    pub fn new() -> Self {
        Self { rows: Vec::with_capacity(BATCH_SIZE), len: 0 }
    }

    /// Fill the batch with up to [`BATCH_SIZE`] rows from `input`, returning how many were read.
    /// A return value of `0` signals end-of-stream.
    pub fn fill(&mut self, input: &mut dyn RowSource, ex: &mut Executor) -> Result<usize> {
        let mut i = 0;
        while i < BATCH_SIZE {
            if i == self.rows.len() {
                self.rows.push(Row::new());
            }
            if !input.next_into(ex, &mut self.rows[i])? {
                break;
            }
            i += 1;
        }
        self.len = i;
        Ok(i)
    }

    #[inline]
    pub fn as_slice(&self) -> &[Row] {
        &self.rows[..self.len]
    }
}

/// Typed scalar aggregate specification over a plain input column reference (or `COUNT(*)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastScalarAgg {
    CountStar,
    CountCol(usize),
    SumInt4(usize),
    SumInt8(usize),
    SumFloat8(usize),
    MinInt4(usize),
    MaxInt4(usize),
    MinInt8(usize),
    MaxInt8(usize),
    MinFloat8(usize),
    MaxFloat8(usize),
    AvgInt4(usize),
    AvgInt8(usize),
    AvgFloat8(usize),
}

/// Unboxed accumulator state matching one [`FastScalarAgg`] variant.
pub enum FastScalarState {
    Count(i64),
    SumInt4 { sum: i128, has: bool },
    SumInt8 { sum: i128, has: bool, overflow: Option<Box<Numeric>> },
    SumFloat8(Option<f64>),
    MinInt4(Option<i32>),
    MaxInt4(Option<i32>),
    MinInt8(Option<i64>),
    MaxInt8(Option<i64>),
    MinFloat8(Option<f64>),
    MaxFloat8(Option<f64>),
    AvgInt { sum: i128, n: i64, overflow: Option<Box<Numeric>> },
    AvgFloat8 { n: i64, sx: f64, sxx: f64 },
}

fn float_overflow() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow")
}

#[inline]
fn for_each_int4(rows: &[Row], col: usize, mut f: impl FnMut(i32)) -> Result<()> {
    for row in rows {
        match row.get(col) {
            Some(Datum::Int4(v)) => f(*v),
            Some(Datum::Null) | None => {}
            Some(other) => return Err(PgError::internal(format!("expected Int4, got {other:?}"))),
        }
    }
    Ok(())
}

#[inline]
fn for_each_int8(rows: &[Row], col: usize, mut f: impl FnMut(i64) -> Result<()>) -> Result<()> {
    for row in rows {
        match row.get(col) {
            Some(Datum::Int8(v)) => f(*v)?,
            Some(Datum::Null) | None => {}
            Some(other) => return Err(PgError::internal(format!("expected Int8, got {other:?}"))),
        }
    }
    Ok(())
}

#[inline]
fn for_each_float8(rows: &[Row], col: usize, mut f: impl FnMut(f64) -> Result<()>) -> Result<()> {
    for row in rows {
        match row.get(col) {
            Some(Datum::Float8(v)) => f(*v)?,
            Some(Datum::Null) | None => {}
            Some(other) => return Err(PgError::internal(format!("expected Float8, got {other:?}"))),
        }
    }
    Ok(())
}

#[inline]
pub(crate) fn add_int8_exact(sum: &mut i128, overflow: &mut Option<Box<Numeric>>, v: i64) -> Result<()> {
    if let Some(num) = overflow.as_mut() {
        **num = arith::add(num, &Numeric::from_i64(v))?;
    } else if let Some(next) = sum.checked_add(i128::from(v)) {
        *sum = next;
    } else {
        *overflow = Some(Box::new(arith::add(&Numeric::from_i128(*sum), &Numeric::from_i64(v))?));
    }
    Ok(())
}

#[inline]
pub(crate) fn step_float8_sum(cur: &mut Option<f64>, v: f64) -> Result<()> {
    *cur = Some(match *cur {
        None => v,
        Some(s) => {
            let r = s + v;
            if r.is_infinite() && !s.is_infinite() && !v.is_infinite() {
                return Err(float_overflow());
            }
            r
        }
    });
    Ok(())
}

/// PG 18.7 `float8_accum` (Youngs-Cramer) update matching `pgarbor_types::agg::basic::FloatAvg`.
#[inline]
pub(crate) fn step_float8_avg(n: &mut i64, sx: &mut f64, sxx: &mut f64, v: f64) -> Result<()> {
    let prev_n = *n as f64;
    let next_n = prev_n + 1.0;
    let next_sx = *sx + v;
    let mut next_sxx = *sxx;
    if *n > 0 {
        let tmp = v * next_n - next_sx;
        next_sxx += tmp * tmp / (next_n * prev_n);
        if next_sx.is_infinite() || next_sxx.is_infinite() {
            if !sx.is_infinite() && !v.is_infinite() {
                return Err(float_overflow());
            }
            next_sxx = f64::NAN;
        }
    } else if v.is_nan() || v.is_infinite() {
        next_sxx = f64::NAN;
    }
    *n += 1;
    *sx = next_sx;
    *sxx = next_sxx;
    Ok(())
}

impl FastScalarAgg {
    /// Convert a planned [`AggCall`] to a fast scalar spec, or `None` when ineligible.
    pub fn from_call(call: &AggCall) -> Option<Self> {
        if call.filter.is_some()
            || call.distinct
            || !call.order_by.is_empty()
            || !call.direct_args.is_empty()
        {
            return None;
        }
        let name = builtin_aggregate(call.agg)?.name;
        let res = call.result_type.oid;
        if call.star {
            return (name == "count" && res == oids::INT8).then_some(Self::CountStar);
        }
        if call.args.len() != 1 || call.arg_types.len() != 1 {
            return None;
        }
        let ExprKind::InputRef(slot) = call.args[0].kind else { return None };
        let col = slot as usize;
        match (name, call.arg_types[0].oid, res) {
            ("count", _, oids::INT8) => Some(Self::CountCol(col)),
            ("sum", oids::INT4, oids::INT8) => Some(Self::SumInt4(col)),
            ("sum", oids::INT8, oids::NUMERIC) => Some(Self::SumInt8(col)),
            ("sum", oids::FLOAT8, oids::FLOAT8) => Some(Self::SumFloat8(col)),
            ("avg", oids::INT4, oids::NUMERIC) => Some(Self::AvgInt4(col)),
            ("avg", oids::INT8, oids::NUMERIC) => Some(Self::AvgInt8(col)),
            ("avg", oids::FLOAT8, oids::FLOAT8) => Some(Self::AvgFloat8(col)),
            ("min", oids::INT4, oids::INT4) => Some(Self::MinInt4(col)),
            ("max", oids::INT4, oids::INT4) => Some(Self::MaxInt4(col)),
            ("min", oids::INT8, oids::INT8) => Some(Self::MinInt8(col)),
            ("max", oids::INT8, oids::INT8) => Some(Self::MaxInt8(col)),
            ("min", oids::FLOAT8, oids::FLOAT8) => Some(Self::MinFloat8(col)),
            ("max", oids::FLOAT8, oids::FLOAT8) => Some(Self::MaxFloat8(col)),
            _ => None,
        }
    }

    /// Initialize an empty accumulator matching this spec.
    #[inline]
    pub fn init(self) -> FastScalarState {
        match self {
            Self::CountStar | Self::CountCol(_) => FastScalarState::Count(0),
            Self::SumInt4(_) => FastScalarState::SumInt4 { sum: 0, has: false },
            Self::SumInt8(_) => FastScalarState::SumInt8 { sum: 0, has: false, overflow: None },
            Self::SumFloat8(_) => FastScalarState::SumFloat8(None),
            Self::MinInt4(_) => FastScalarState::MinInt4(None),
            Self::MaxInt4(_) => FastScalarState::MaxInt4(None),
            Self::MinInt8(_) => FastScalarState::MinInt8(None),
            Self::MaxInt8(_) => FastScalarState::MaxInt8(None),
            Self::MinFloat8(_) => FastScalarState::MinFloat8(None),
            Self::MaxFloat8(_) => FastScalarState::MaxFloat8(None),
            Self::AvgInt4(_) | Self::AvgInt8(_) => FastScalarState::AvgInt { sum: 0, n: 0, overflow: None },
            Self::AvgFloat8(_) => FastScalarState::AvgFloat8 { n: 0, sx: 0.0, sxx: 0.0 },
        }
    }

    /// Accumulate a full batch of rows with a single variant dispatch per batch.
    #[inline]
    pub fn step_batch(self, acc: &mut FastScalarState, rows: &[Row]) -> Result<()> {
        match (self, acc) {
            (Self::CountStar, FastScalarState::Count(n)) => {
                *n += rows.len() as i64;
                Ok(())
            }
            (Self::CountCol(col), FastScalarState::Count(n)) => {
                let mut count = 0i64;
                for row in rows {
                    if row.get(col).is_some_and(|d| !d.is_null()) {
                        count += 1;
                    }
                }
                *n += count;
                Ok(())
            }
            (Self::SumInt4(col), FastScalarState::SumInt4 { sum, has }) => for_each_int4(rows, col, |v| {
                *sum += i128::from(v);
                *has = true;
            }),
            (Self::AvgInt4(col), FastScalarState::AvgInt { sum, n, .. }) => for_each_int4(rows, col, |v| {
                *sum += i128::from(v);
                *n += 1;
            }),
            (Self::MinInt4(col), FastScalarState::MinInt4(cur)) => for_each_int4(rows, col, |v| {
                if cur.is_none_or(|c| v <= c) {
                    *cur = Some(v);
                }
            }),
            (Self::MaxInt4(col), FastScalarState::MaxInt4(cur)) => for_each_int4(rows, col, |v| {
                if cur.is_none_or(|c| v >= c) {
                    *cur = Some(v);
                }
            }),
            (Self::SumInt8(col), FastScalarState::SumInt8 { sum, has, overflow }) => {
                for_each_int8(rows, col, |v| {
                    *has = true;
                    add_int8_exact(sum, overflow, v)
                })
            }
            (Self::AvgInt8(col), FastScalarState::AvgInt { sum, n, overflow }) => {
                for_each_int8(rows, col, |v| {
                    *n += 1;
                    add_int8_exact(sum, overflow, v)
                })
            }
            (Self::MinInt8(col), FastScalarState::MinInt8(cur)) => for_each_int8(rows, col, |v| {
                if cur.is_none_or(|c| v <= c) {
                    *cur = Some(v);
                }
                Ok(())
            }),
            (Self::MaxInt8(col), FastScalarState::MaxInt8(cur)) => for_each_int8(rows, col, |v| {
                if cur.is_none_or(|c| v >= c) {
                    *cur = Some(v);
                }
                Ok(())
            }),
            (Self::SumFloat8(col), FastScalarState::SumFloat8(cur)) => {
                for_each_float8(rows, col, |v| step_float8_sum(cur, v))
            }
            (Self::AvgFloat8(col), FastScalarState::AvgFloat8 { n, sx, sxx }) => {
                for_each_float8(rows, col, |v| step_float8_avg(n, sx, sxx, v))
            }
            (Self::MinFloat8(col), FastScalarState::MinFloat8(cur)) => for_each_float8(rows, col, |v| {
                // PG `float8smaller`: NaN sorts highest; ties take the newer value.
                let replace = match *cur {
                    None => true,
                    Some(c) => if v.is_nan() { c.is_nan() } else { c.is_nan() || v <= c },
                };
                if replace {
                    *cur = Some(v);
                }
                Ok(())
            }),
            (Self::MaxFloat8(col), FastScalarState::MaxFloat8(cur)) => for_each_float8(rows, col, |v| {
                // PG `float8larger`: NaN sorts highest; ties take the newer value.
                if cur.is_none_or(|c| v.is_nan() || (!c.is_nan() && v >= c)) {
                    *cur = Some(v);
                }
                Ok(())
            }),
            _ => Err(PgError::internal("mismatched fast scalar aggregate spec and state")),
        }
    }
}

impl FastScalarState {
    /// Finalize this accumulator into its PostgreSQL 18.7 result [`Datum`].
    pub fn finalize(&self) -> Result<Datum> {
        match self {
            Self::Count(n) => Ok(Datum::Int8(*n)),
            Self::SumInt4 { sum, has } => {
                if !*has {
                    return Ok(Datum::Null);
                }
                let v = i64::try_from(*sum).map_err(|_| {
                    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
                })?;
                Ok(Datum::Int8(v))
            }
            Self::SumInt8 { sum, has, overflow } => {
                if !*has {
                    return Ok(Datum::Null);
                }
                Ok(Datum::Numeric(match overflow {
                    Some(num) => num.as_ref().clone(),
                    None => Numeric::from_i128(*sum),
                }))
            }
            Self::SumFloat8(cur) => Ok(cur.map_or(Datum::Null, Datum::Float8)),
            Self::MinInt4(cur) | Self::MaxInt4(cur) => Ok(cur.map_or(Datum::Null, Datum::Int4)),
            Self::MinInt8(cur) | Self::MaxInt8(cur) => Ok(cur.map_or(Datum::Null, Datum::Int8)),
            Self::MinFloat8(cur) | Self::MaxFloat8(cur) => Ok(cur.map_or(Datum::Null, Datum::Float8)),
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
            Self::AvgFloat8 { n, sx, .. } => {
                if *n == 0 { Ok(Datum::Null) } else { Ok(Datum::Float8(*sx / *n as f64)) }
            }
        }
    }
}

/// Compile aggregate calls if every call qualifies for the vectorized scalar fast path.
pub fn compile_scalar_aggs<'a>(
    calls: impl IntoIterator<Item = &'a AggCall>,
) -> Option<Vec<FastScalarAgg>> {
    calls.into_iter().map(FastScalarAgg::from_call).collect::<Option<Vec<_>>>().filter(|s| !s.is_empty())
}

/// Run compiled [`FastScalarAgg`] specs over `input` in [`BATCH_SIZE`]-row chunks.
pub fn run_fast_scalar_agg(
    input: &mut dyn RowSource,
    ex: &mut Executor,
    specs: &[FastScalarAgg],
    ticks: &mut u32,
) -> Result<Row> {
    let mut accs: Vec<FastScalarState> = specs.iter().copied().map(FastScalarAgg::init).collect();
    let mut batch = RowBatch::new();
    loop {
        let n = batch.fill(input, ex)?;
        if n == 0 {
            break;
        }
        *ticks = ticks.wrapping_add(n as u32);
        ex.check_interrupts()?;
        let rows = batch.as_slice();
        for (spec, acc) in specs.iter().copied().zip(accs.iter_mut()) {
            spec.step_batch(acc, rows)?;
        }
    }
    accs.iter().map(FastScalarState::finalize).collect()
}

/// Attempt to compute an ungrouped scalar aggregate via the 128-row batched fast path.
///
/// Returns `Ok(None)` without consuming any rows from `input` when any call uses `DISTINCT`,
/// `FILTER`, `ORDER BY`, direct args, expressions beyond a plain column ref, or unsupported types.
pub fn try_fast_scalar_agg<'a>(
    input: &mut dyn RowSource,
    ex: &mut Executor,
    calls: impl IntoIterator<Item = &'a AggCall>,
    ticks: &mut u32,
) -> Result<Option<Row>> {
    let Some(specs) = compile_scalar_aggs(calls) else { return Ok(None) };
    run_fast_scalar_agg(input, ex, &specs, ticks).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    use pgarbor_common::Oid;
    use pgarbor_plan::plan::SortKeySpec;
    use pgarbor_sql::ir::BoundExpr;
    use pgarbor_types::agg::{make_aggregate, AggSpec};
    use pgarbor_types::TypeId;

    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::eval_call::with_collated_ctx;
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// `MemTxn` wrapper that returns `QUERY_CANCELED` once `cancel` becomes true.
    struct CancelTxn { inner: MemTxn, cancel: Option<Arc<AtomicBool>> }
    impl pgarbor_common::KvRead for CancelTxn {
        fn get(&self, k: &[u8]) -> Result<Option<Vec<u8>>> { self.inner.get(k) }
        fn scan<'a>(&'a self, l: std::ops::Bound<&[u8]>, u: std::ops::Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> { self.inner.scan(l, u) }
        fn scan_rev<'a>(&'a self, l: std::ops::Bound<&[u8]>, u: std::ops::Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> { self.inner.scan_rev(l, u) }
    }
    impl pgarbor_common::KvWrite for CancelTxn {
        fn put(&mut self, k: &[u8], v: &[u8]) -> Result<()> { self.inner.put(k, v) }
        fn delete(&mut self, k: &[u8]) -> Result<bool> { self.inner.delete(k) }
    }
    impl crate::txn::ExecTxn for CancelTxn {
        fn txn_id(&self) -> u64 { self.inner.txn_id() }
        fn isolation(&self) -> pgarbor_core::IsolationLevel { self.inner.isolation() }
        fn is_read_only(&self) -> bool { self.inner.is_read_only() }
        fn check_interrupts(&self) -> Result<()> {
            if self.cancel.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) { Err(PgError::new(SqlState::QUERY_CANCELED, "canceling statement due to user request")) } else { Ok(()) }
        }
        fn check_writable(&self, c: &str) -> Result<()> { self.inner.check_writable(c) }
        fn alloc_rowids(&mut self, r: pgarbor_common::RelId, n: u64) -> Result<std::ops::Range<u64>> { self.inner.alloc_rowids(r, n) }
        fn alloc_slots(&mut self, r: pgarbor_common::RelId, n: u64) -> Result<std::ops::Range<u64>> { self.inner.alloc_slots(r, n) }
        fn put_fresh(&mut self, k: &[u8], v: &[u8]) -> Result<()> { self.inner.put_fresh(k, v) }
        fn lock_current(&mut self, k: &[u8], m: pgarbor_core::locks::LockMode, p: pgarbor_core::WaitPolicy) -> Result<crate::txn::LatestRead> { self.inner.lock_current(k, m, p) }
        fn pending_list(&mut self, i: Oid, c: &mut dyn FnMut(&mut pgarbor_core::PendingList)) { self.inner.pending_list(i, c) }
        fn lock_relation(&mut self, r: pgarbor_common::RelId, m: pgarbor_core::locks::LockMode, p: pgarbor_core::WaitPolicy) -> Result<bool> { self.inner.lock_relation(r, m, p) }
        fn unlock_relation(&mut self, r: pgarbor_common::RelId, m: pgarbor_core::locks::LockMode) -> Result<()> { self.inner.unlock_relation(r, m) }
        fn lock_relation_session(&mut self, r: pgarbor_common::RelId, m: pgarbor_core::locks::LockMode) -> Result<()> { self.inner.lock_relation_session(r, m) }
        fn unlock_relation_session(&mut self, r: pgarbor_common::RelId, m: pgarbor_core::locks::LockMode) -> Result<()> { self.inner.unlock_relation_session(r, m) }
        fn lock_ddl(&mut self) -> Result<()> { self.inner.lock_ddl() }
        fn try_lock_ddl(&mut self, s: bool) -> Result<bool> { self.inner.try_lock_ddl(s) }
        fn lock_shared_ddl(&mut self) -> Result<()> { self.inner.lock_shared_ddl() }
        fn create_database(&mut self, o: Oid, s: pgarbor_core::txn::DatabaseSource) -> Result<()> { self.inner.create_database(o, s) }
        fn drop_database(&mut self, o: Oid, n: &str, f: bool) -> Result<()> { self.inner.drop_database(o, n, f) }
        fn other_database_session_roles(&self, o: Oid) -> Vec<Oid> { self.inner.other_database_session_roles(o) }
        fn ensure_rewrite_snapshot(&mut self, t: &[pgarbor_common::RelId]) -> Result<()> { self.inner.ensure_rewrite_snapshot(t) }
        fn require_unused_database(&self, o: Oid, n: &str) -> Result<()> { self.inner.require_unused_database(o, n) }
        fn committed_database(&self, o: Oid) -> Result<Option<Box<dyn pgarbor_common::KvRead>>> { self.inner.committed_database(o) }
        fn advisory_lock(&mut self, k: pgarbor_core::locks::AdvisoryKey, m: pgarbor_core::locks::AdvisoryMode, s: pgarbor_core::locks::AdvisoryScope, w: bool) -> Result<bool> { self.inner.advisory_lock(k, m, s, w) }
        fn advisory_unlock(&mut self, k: pgarbor_core::locks::AdvisoryKey, m: pgarbor_core::locks::AdvisoryMode) -> Result<pgarbor_core::locks::UnlockResult> { self.inner.advisory_unlock(k, m) }
        fn advisory_unlock_all(&mut self) -> Result<()> { self.inner.advisory_unlock_all() }
        fn alloc_oid(&mut self, s: &dyn Fn(&dyn pgarbor_common::KvRead) -> Result<Oid>) -> Result<Oid> { self.inner.alloc_oid(s) }
        fn next_attribute_version(&mut self, a: u64) -> Result<u64> { self.inner.next_attribute_version(a) }
        fn seq_nextval(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams) -> Result<i64> { self.inner.seq_nextval(r, p) }
        fn seq_setval(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams, v: i64, c: bool) -> Result<i64> { self.inner.seq_setval(r, p, v, c) }
        fn seq_currval(&self, r: pgarbor_common::RelId, n: &str) -> Result<i64> { self.inner.seq_currval(r, n) }
        fn seq_lastval(&self) -> Result<(pgarbor_common::RelId, i64)> { self.inner.seq_lastval() }
        fn seq_state(&self, r: pgarbor_common::RelId) -> Result<pgarbor_core::sequence::SequenceState> { self.inner.seq_state(r) }
        fn seq_create(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams) -> Result<()> { self.inner.seq_create(r, p) }
        fn seq_restart(&mut self, r: pgarbor_common::RelId, v: i64) -> Result<()> { self.inner.seq_restart(r, v) }
        fn seq_drop(&mut self, r: pgarbor_common::RelId) -> Result<()> { self.inner.seq_drop(r) }
    }

    struct SliceSource<'a> {
        rows: &'a [Row],
        pos: usize,
        cancel_at: Option<(usize, Arc<AtomicBool>)>,
    }

    impl<'a> SliceSource<'a> {
        fn new(rows: &'a [Row]) -> Self {
            Self { rows, pos: 0, cancel_at: None }
        }
    }

    impl RowSource for SliceSource<'_> {
        fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
            let mut row = Row::new();
            Ok(self.next_into(ex, &mut row)?.then_some(row))
        }
        fn next_into(&mut self, _ex: &mut Executor, out: &mut Row) -> Result<bool> {
            let Some(src) = self.rows.get(self.pos) else { return Ok(false) };
            self.pos += 1;
            if let Some((at, flag)) = &self.cancel_at && self.pos == *at { flag.store(true, Ordering::Relaxed); }
            out.clear();
            out.extend_from_slice(src);
            Ok(true)
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> { self.pos = 0; Ok(()) }
    }

    fn ty(oid: Oid) -> TypeId {
        TypeId { oid, typmod: -1 }
    }

    fn agg_call(oid: Oid, name: &str, col: u32, arg_oid: Oid, res_oid: Oid) -> AggCall {
        AggCall {
            agg: oid,
            name: name.to_string(),
            args: vec![BoundExpr::input_ref(col, ty(arg_oid))],
            direct_args: Vec::new(),
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            result_type: ty(res_oid),
            arg_types: vec![ty(arg_oid)],
        }
    }

    fn count_star() -> AggCall {
        AggCall { star: true, args: Vec::new(), arg_types: Vec::new(), ..agg_call(2803, "count", 0, oids::INT8, oids::INT8) }
    }

    fn with_executor<T>(cancel: Option<Arc<AtomicBool>>, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(42u128));
        let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = CancelTxn { inner: MemTxn::new(), cancel };
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn run_reference(ex: &Executor, calls: &[AggCall], rows: &[Row]) -> Result<Row> {
        let mut states = Vec::with_capacity(calls.len());
        for c in calls {
            let spec = AggSpec { agg_oid: c.agg, arg_types: c.arg_types.clone(), result_type: c.result_type, direct_args: Vec::new(), sort_orders: Vec::new() };
            states.push(with_collated_ctx(ex.cx, 0, &c.arg_types, c.result_type, |fc| make_aggregate(&spec, fc))?);
        }
        for row in rows {
            for (c, state) in calls.iter().zip(states.iter_mut()) {
                with_collated_ctx(ex.cx, 0, &c.arg_types, c.result_type, |fc| {
                    if c.star { state.transition(&[], fc) }
                    else if let ExprKind::InputRef(slot) = c.args[0].kind { state.transition(&[row.get(slot as usize).cloned().unwrap_or(Datum::Null)], fc) }
                    else { Ok(()) }
                })?;
            }
        }
        calls.iter().zip(states.iter()).map(|(c, state)| with_collated_ctx(ex.cx, 0, &c.arg_types, c.result_type, |fc| state.finalize(fc))).collect()
    }

    fn datum_bit_eq(a: &Datum, b: &Datum) -> bool {
        match (a, b) {
            (Datum::Null, Datum::Null) => true,
            (Datum::Int8(x), Datum::Int8(y)) => x == y,
            (Datum::Int4(x), Datum::Int4(y)) => x == y,
            (Datum::Float8(x), Datum::Float8(y)) => x.to_bits() == y.to_bits(),
            (Datum::Numeric(x), Datum::Numeric(y)) => x.pg_cmp(y) == std::cmp::Ordering::Equal,
            _ => false,
        }
    }

    fn all_supported_calls() -> Vec<AggCall> {
        vec![
            count_star(), agg_call(2147, "count", 0, oids::INT4, oids::INT8),
            agg_call(2108, "sum", 0, oids::INT4, oids::INT8), agg_call(2101, "avg", 0, oids::INT4, oids::NUMERIC),
            agg_call(2132, "min", 0, oids::INT4, oids::INT4), agg_call(2116, "max", 0, oids::INT4, oids::INT4),
            agg_call(2107, "sum", 1, oids::INT8, oids::NUMERIC), agg_call(2100, "avg", 1, oids::INT8, oids::NUMERIC),
            agg_call(2131, "min", 1, oids::INT8, oids::INT8), agg_call(2115, "max", 1, oids::INT8, oids::INT8),
            agg_call(2111, "sum", 2, oids::FLOAT8, oids::FLOAT8), agg_call(2105, "avg", 2, oids::FLOAT8, oids::FLOAT8),
            agg_call(2136, "min", 2, oids::FLOAT8, oids::FLOAT8), agg_call(2120, "max", 2, oids::FLOAT8, oids::FLOAT8),
        ]
    }

    fn assert_equiv(calls: &[AggCall], rows: &[Row]) {
        with_executor(None, |ex| {
            let expected = run_reference(ex, calls, rows)?;
            let mut src = SliceSource::new(rows);
            let mut ticks = 0;
            let got = try_fast_scalar_agg(&mut src, ex, calls, &mut ticks)?.expect("fast path");
            assert_eq!(got.len(), expected.len());
            for (i, (g, e)) in got.iter().zip(expected.iter()).enumerate() {
                assert!(datum_bit_eq(g, e), "agg #{i} mismatch: got {g:?}, expected {e:?}");
            }
            assert_eq!(src.pos, rows.len());
            Ok(())
        })
        .expect("equivalence check");
    }

    #[test]
    fn equiv_empty_all_null_mixed_null_and_boundaries() {
        let calls = all_supported_calls();
        assert_equiv(&calls, &[]);
        assert_equiv(&calls, &vec![vec![Datum::Null, Datum::Null, Datum::Null]; 5]);
        let mixed = vec![
            vec![Datum::Int4(i32::MAX), Datum::Int8(i64::MAX), Datum::Float8(-0.0)],
            vec![Datum::Null, Datum::Null, Datum::Null],
            vec![Datum::Int4(i32::MAX), Datum::Int8(i64::MAX), Datum::Float8(0.0)],
            vec![Datum::Int4(i32::MIN), Datum::Int8(i64::MIN), Datum::Float8(-42.5)],
            vec![Datum::Int4(-7), Datum::Int8(i64::MIN), Datum::Float8(100.25)],
        ];
        assert_equiv(&calls, &mixed);
        let big_int8 = vec![
            vec![Datum::Int4(1), Datum::Int8(i64::MAX), Datum::Float8(1.5)],
            vec![Datum::Int4(2), Datum::Int8(i64::MAX), Datum::Float8(2.5)],
            vec![Datum::Int4(3), Datum::Int8(i64::MAX), Datum::Float8(3.5)],
        ];
        assert_equiv(&calls, &big_int8);
        with_executor(None, |ex| {
            let sum_i8 = [agg_call(2107, "sum", 1, oids::INT8, oids::NUMERIC)];
            let mut ticks = 0;
            let got = try_fast_scalar_agg(&mut SliceSource::new(&big_int8), ex, &sum_i8, &mut ticks)?.expect("fast");
            assert_eq!(got, vec![Datum::Numeric(Numeric::from_i128(i128::from(i64::MAX) * 3))]);
            Ok(())
        })
        .expect("exact i128->numeric sum");
    }

    #[test]
    fn equiv_float8_nan_inf_and_overflow() {
        let f8 = [
            agg_call(2111, "sum", 0, oids::FLOAT8, oids::FLOAT8),
            agg_call(2105, "avg", 0, oids::FLOAT8, oids::FLOAT8),
            agg_call(2136, "min", 0, oids::FLOAT8, oids::FLOAT8),
            agg_call(2120, "max", 0, oids::FLOAT8, oids::FLOAT8),
        ];
        let cases = [
            vec![vec![Datum::Float8(f64::NAN)], vec![Datum::Float8(1.0)]],
            vec![vec![Datum::Float8(1.0)], vec![Datum::Float8(f64::NAN)]],
            vec![vec![Datum::Float8(f64::INFINITY)], vec![Datum::Float8(-10.0)]],
            vec![vec![Datum::Float8(f64::NEG_INFINITY)], vec![Datum::Float8(10.0)]],
            vec![vec![Datum::Float8(f64::INFINITY)], vec![Datum::Float8(f64::NEG_INFINITY)]],
            vec![vec![Datum::Float8(-0.0)], vec![Datum::Float8(0.0)]],
            vec![vec![Datum::Float8(0.0)], vec![Datum::Float8(-0.0)]],
        ];
        for rows in &cases {
            assert_equiv(&f8, rows);
        }
        let overflow_rows = vec![vec![Datum::Float8(1e308)], vec![Datum::Float8(1e308)]];
        let yc_overflow_rows = vec![vec![Datum::Float8(1e200)], vec![Datum::Float8(-1e200)]];
        with_executor(None, |ex| {
            let mut ticks = 0;
            let e1 = try_fast_scalar_agg(&mut SliceSource::new(&overflow_rows), ex, &f8[0..1], &mut ticks)
                .expect_err("sum overflow");
            assert_eq!(e1.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
            let e2 = try_fast_scalar_agg(&mut SliceSource::new(&yc_overflow_rows), ex, &f8[1..2], &mut ticks)
                .expect_err("avg Youngs-Cramer overflow");
            assert_eq!(e2.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
            Ok(())
        })
        .expect("float8 overflow checks");
    }

    #[test]
    fn equiv_multi_batch_boundaries_and_interrupts() {
        let calls = all_supported_calls();
        for len in [0usize, 1, 127, 128, 129, 300] {
            let rows: Vec<Row> = (0..len)
                .map(|i| {
                    if i % 5 == 0 {
                        vec![Datum::Null, Datum::Null, Datum::Null]
                    } else {
                        vec![Datum::Int4(i as i32 - 50), Datum::Int8((i as i64) * 1_000_000), Datum::Float8((i as f64) * 0.5)]
                    }
                })
                .collect();
            assert_equiv(&calls, &rows);
        }
        let rows: Vec<Row> = (0..300).map(|i| vec![Datum::Int4(i)]).collect();
        let cancel = Arc::new(AtomicBool::new(false));
        with_executor(Some(Arc::clone(&cancel)), |ex| {
            let mut src = SliceSource::new(&rows);
            src.cancel_at = Some((10, cancel));
            let call = [agg_call(2108, "sum", 0, oids::INT4, oids::INT8)];
            let mut ticks = 0;
            let err = try_fast_scalar_agg(&mut src, ex, &call, &mut ticks).expect_err("should cancel");
            assert_eq!(err.sqlstate, SqlState::QUERY_CANCELED);
            assert_eq!(src.pos, BATCH_SIZE);
            Ok(())
        })
        .expect("interrupt test");
    }

    #[test]
    fn fallback_returns_none_without_consuming_rows() {
        let rows = vec![vec![Datum::Int4(1)]];
        let mut distinct = agg_call(2108, "sum", 0, oids::INT4, oids::INT8);
        distinct.distinct = true;
        let mut filtered = agg_call(2108, "sum", 0, oids::INT4, oids::INT8);
        filtered.filter = Some(BoundExpr::input_ref(0, ty(oids::BOOL)));
        let mut ordered = agg_call(2108, "sum", 0, oids::INT4, oids::INT8);
        ordered.order_by.push(SortKeySpec { expr: BoundExpr::input_ref(0, ty(oids::INT4)), descending: false, nulls_first: false, collation: 0, using_op: None });
        let mut direct = agg_call(2108, "sum", 0, oids::INT4, oids::INT8);
        direct.direct_args.push(BoundExpr::input_ref(0, ty(oids::INT4)));
        let mut non_col = agg_call(2108, "sum", 0, oids::INT4, oids::INT8);
        non_col.args = vec![BoundExpr::null(ty(oids::INT4))];
        let ineligible = [
            distinct,
            filtered,
            ordered,
            direct,
            non_col,
            agg_call(2114, "sum", 0, oids::NUMERIC, oids::NUMERIC),
            agg_call(2517, "bool_and", 0, oids::BOOL, oids::BOOL),
        ];
        with_executor(None, |ex| {
            for call in &ineligible {
                let mut src = SliceSource::new(&rows);
                let mut ticks = 0;
                let res = try_fast_scalar_agg(&mut src, ex, std::slice::from_ref(call), &mut ticks)?;
                assert!(res.is_none(), "expected fallback for {:?}", call.name);
                assert_eq!(src.pos, 0, "must not consume rows on fallback");
            }
            Ok(())
        })
        .expect("fallback checks");
    }

    #[test]
    fn bench_100k_rows_row_by_row_vs_batched() {
        let rows: Vec<Row> = (0..100_000i32)
            .map(|i| vec![Datum::Int4(i), Datum::Int8(i64::from(i)), Datum::Float8(f64::from(i) * 0.25)])
            .collect();
        let calls = [
            count_star(),
            agg_call(2108, "sum", 0, oids::INT4, oids::INT8),
            agg_call(2107, "sum", 1, oids::INT8, oids::NUMERIC),
            agg_call(2105, "avg", 2, oids::FLOAT8, oids::FLOAT8),
        ];
        with_executor(None, |ex| {
            let t0 = Instant::now();
            let expected = run_reference(ex, &calls, &rows)?;
            let row_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let mut src = SliceSource::new(&rows);
            let mut ticks = 0;
            let t1 = Instant::now();
            let got = try_fast_scalar_agg(&mut src, ex, &calls, &mut ticks)?.expect("fast path");
            let batch_ms = t1.elapsed().as_secs_f64() * 1000.0;

            for (g, e) in got.iter().zip(expected.iter()) {
                assert!(datum_bit_eq(g, e), "mismatch: got {g:?}, expected {e:?}");
            }
            eprintln!("100k-row scalar agg: row_by_row={row_ms:.2}ms batched={batch_ms:.2}ms");
            Ok(())
        })
        .expect("100k benchmark");
    }
}
