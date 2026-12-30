//! `btree_gist` and `btree_gin`: the distance functions behind `<->` and the comparisons that can be
//! called from SQL. The support functions of the operator classes only run inside PostgreSQL's
//! indexes; here every row an index scan returns is checked with the operator itself.

use super::{arg, int4, scalar, Output};
use crate::compare::cmp_datums;
use crate::context::TypeEnv;
use crate::datum::{Datum, Interval};
use crate::{oids, TypeId};
use pgarbor_common::{PgError, Result, SqlState};

const MICROS_PER_DAY: i64 = 86_400_000_000;
const INFINITE: Interval = Interval { months: i32::MAX, days: i32::MAX, micros: i64::MAX };
const MINUS_INFINITE: Interval = Interval { months: i32::MIN, days: i32::MIN, micros: i64::MIN };

fn out_of_range(what: &str) -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("{what} out of range"))
}

fn float_distance(a: f64, b: f64, distance: f64) -> Result<f64> {
    if distance.is_infinite() && !a.is_infinite() && !b.is_infinite() {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
    }
    Ok(distance.abs())
}

fn timestamp_distance(a: i64, b: i64) -> Result<Interval> {
    if [a, b].iter().any(|t| matches!(*t, i64::MIN | i64::MAX)) {
        return Ok(INFINITE);
    }
    let apart = a.checked_sub(b).and_then(i64::checked_abs);
    let apart = apart.ok_or_else(|| PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "interval out of range"))?;
    let days = (apart / MICROS_PER_DAY) as i32;
    Ok(Interval { months: 0, days, micros: apart % MICROS_PER_DAY })
}

/// `|a - b|`, field by field; the sign is that of the whole interval.
fn interval_distance(env: &dyn TypeEnv, a: Interval, b: Interval) -> Result<Interval> {
    let overflow = || PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "interval out of range");
    let is_infinite = |i: Interval| i == INFINITE || i == MINUS_INFINITE;
    if is_infinite(a) || is_infinite(b) {
        // Two infinities of the same sign have no difference.
        return if a == b { Err(overflow()) } else { Ok(INFINITE) };
    }
    let minus = |a: Interval, b: Interval| {
        let fields = (a.months.checked_sub(b.months), a.days.checked_sub(b.days), a.micros.checked_sub(b.micros));
        match fields {
            (Some(months), Some(days), Some(micros)) => Ok(Interval { months, days, micros }),
            _ => Err(overflow()),
        }
    };
    let zero = Interval { months: 0, days: 0, micros: 0 };
    let difference = minus(a, b)?;
    let negative = cmp_datums(env, TypeId::of(oids::INTERVAL), &Datum::Interval(difference), &Datum::Interval(zero))?.is_lt();
    if negative { minus(zero, difference) } else { Ok(difference) }
}

pub(super) fn call(env: &dyn TypeEnv, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    if symbol == "gist_translate_cmptype_btree" {
        // COMPARE_LT to COMPARE_GT are the btree strategies 1 to 5.
        return scalar(Datum::Int2(match int4(args, 0)? {
            n @ 1..=5 => n as i16,
            _ => 0,
        }));
    }
    if symbol == "gin_numeric_cmp" {
        let order = cmp_datums(env, TypeId::of(oids::NUMERIC), arg(args, 0)?, arg(args, 1)?)?;
        return scalar(Datum::Int4(order as i32));
    }
    if !symbol.ends_with("_dist") || args.len() != 2 {
        return Ok(None);
    }
    let distance = match (symbol, arg(args, 0)?, arg(args, 1)?) {
        ("int2_dist", Datum::Int2(a), Datum::Int2(b)) => {
            Datum::Int2(a.checked_sub(*b).and_then(i16::checked_abs).ok_or_else(|| out_of_range("smallint"))?)
        }
        ("int4_dist", Datum::Int4(a), Datum::Int4(b)) => {
            Datum::Int4(a.checked_sub(*b).and_then(i32::checked_abs).ok_or_else(|| out_of_range("integer"))?)
        }
        ("int8_dist" | "cash_dist", Datum::Int8(a), Datum::Int8(b)) => {
            let what = if symbol == "cash_dist" { "money" } else { "bigint" };
            Datum::Int8(a.checked_sub(*b).and_then(i64::checked_abs).ok_or_else(|| out_of_range(what))?)
        }
        ("oid_dist", Datum::Oid(a), Datum::Oid(b)) => Datum::Oid(a.abs_diff(*b)),
        ("float4_dist", Datum::Float4(a), Datum::Float4(b)) => {
            Datum::Float4(float_distance(f64::from(*a), f64::from(*b), f64::from(a - b))? as f32)
        }
        ("float8_dist", Datum::Float8(a), Datum::Float8(b)) => Datum::Float8(float_distance(*a, *b, a - b)?),
        ("date_dist", Datum::Date(a), Datum::Date(b)) => {
            if [a, b].iter().any(|d| matches!(**d, i32::MIN | i32::MAX)) {
                return Err(PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "cannot subtract infinite dates"));
            }
            Datum::Int4(a.checked_sub(*b).and_then(i32::checked_abs).ok_or_else(|| out_of_range("integer"))?)
        }
        ("time_dist", Datum::Time(a), Datum::Time(b)) => {
            Datum::Interval(Interval { months: 0, days: 0, micros: a.abs_diff(*b) as i64 })
        }
        ("ts_dist", Datum::Timestamp(a), Datum::Timestamp(b))
        | ("tstz_dist", Datum::TimestampTz(a), Datum::TimestampTz(b)) => Datum::Interval(timestamp_distance(*a, *b)?),
        ("interval_dist", Datum::Interval(a), Datum::Interval(b)) => Datum::Interval(interval_distance(env, *a, *b)?),
        _ => return Ok(None),
    };
    scalar(distance)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::BuiltinTypeEnv;

    #[test]
    fn date_dist_rejects_i32_overflow() {
        let env = BuiltinTypeEnv;
        let err = call(&env, "date_dist", &[Datum::Date(i32::MAX - 1), Datum::Date(-100)])
            .err()
            .expect("distant dates must overflow int4");
        assert_eq!(err.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
        let err_neg = call(&env, "date_dist", &[Datum::Date(-100), Datum::Date(i32::MAX - 1)])
            .err()
            .expect("reversed distant dates must overflow int4");
        assert_eq!(err_neg.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
        let ok = call(&env, "date_dist", &[Datum::Date(10), Datum::Date(-5)]).unwrap();
        assert!(matches!(ok, Some(Output::Scalar(Datum::Int4(15)))));
    }
}
