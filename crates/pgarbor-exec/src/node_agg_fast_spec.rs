//! Unboxed scalar aggregate specs and accumulators preserving PG 18.7 semantics for [`super`].

use super::*;

/// Unboxed scalar aggregate specification for common non-DISTINCT, non-FILTER, non-ORDER-BY
/// aggregates reading directly from an input column slot or checked binary arithmetic expression.
#[derive(Clone, Copy, Debug)]
pub(super) enum FastAggSpec {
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
pub(super) enum FastAgg {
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
    pub(super) fn from_call(c: &AggCallRt, is_default_acl: impl Fn(Oid) -> bool) -> Option<Self> {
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
    pub(super) fn init(self) -> FastAgg {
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
    pub(super) fn single_col_of_specs(specs: &[FastAggSpec]) -> std::result::Result<Option<usize>, ()> {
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
    pub(super) fn step_scalar(self, acc: &mut FastAgg, tag: u8, bits: u64) -> Result<bool> {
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
                        let tmp_sq = tmp * tmp;
                        next_sxx += tmp_sq / (next_n * prev_n);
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
    pub(super) fn step(self, acc: &mut FastAgg, row: &[Datum]) -> Result<()> {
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
                        let tmp_sq = tmp * tmp;
                        next_sxx += tmp_sq / (next_n * prev_n);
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
                if let Some(v) = arg.eval_int4(row)?
                    && cur.is_none_or(|c| v <= c) {
                        *cur = Some(v);
                    }
            }
            (Self::MaxInt4 { arg }, FastAgg::MaxInt4 { cur }) => {
                if let Some(v) = arg.eval_int4(row)?
                    && cur.is_none_or(|c| v >= c) {
                        *cur = Some(v);
                    }
            }
            (Self::MinInt8 { arg }, FastAgg::MinInt8 { cur }) => {
                if let Some(v) = arg.eval_int8(row)?
                    && cur.is_none_or(|c| v <= c) {
                        *cur = Some(v);
                    }
            }
            (Self::MaxInt8 { arg }, FastAgg::MaxInt8 { cur }) => {
                if let Some(v) = arg.eval_int8(row)?
                    && cur.is_none_or(|c| v >= c) {
                        *cur = Some(v);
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
    pub(super) fn finalize(&self) -> Result<Datum> {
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
