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
        let tmp_sq = tmp * tmp;
        next_sxx += tmp_sq / (next_n * prev_n);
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
#[path = "batch_tests.rs"]
mod tests;
