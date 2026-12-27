//! How many rows a set-returning function is expected to return (PG `get_function_rows`): what its
//! support function says (`pg_proc.prosupport`, `SupportRequestRows`), else `prorows`.
//!
//! The support functions are the builtin ones, known by their C symbol, so a user function that names one
//! with `SUPPORT` is estimated like the builtin function it was written for. Arguments that are not
//! constants give no answer, as in PostgreSQL.
use pgarbor_catalog::builtin::proc_support;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind, FuncCallExpr};
use pgarbor_types::numeric::arith::{add, div_trunc, sign, sub};
use pgarbor_types::numeric::funcs::to_f64;
use pgarbor_types::numeric::Numeric;
use pgarbor_types::Datum;

/// PG `prorows` of the builtin set-returning functions without a value of their own.
const DEFAULT_ROWS: f64 = 1000.0;
/// PG `MAXIMUM_ROWCOUNT`.
const MAX_ROWS: f64 = 1e100;
const DAY_MICROS: f64 = 86_400e6;

/// Rows of one call, at least 1.
pub(crate) fn estimate(env: &CatalogEnv, call: &FuncCallExpr) -> f64 {
    let (support, declared) = match env.snapshot().function(call.func) {
        Some(f) => (f.support, f64::from(f.rows)),
        None => (proc_support::builtin(call.func), DEFAULT_ROWS),
    };
    supported_rows(env, support, &call.args).unwrap_or(declared).max(1.0)
}

/// The answer of support function `support` for a call with `args`.
fn supported_rows(env: &CatalogEnv, support: Oid, args: &[BoundExpr]) -> Option<f64> {
    if crate::planner_support::is_test_support(env, support) {
        // `SupportRequestRows`: the first two arguments, when both are constants; a step is ignored.
        return match args {
            [BoundExpr { kind: ExprKind::Const(Datum::Int4(from)), .. }, BoundExpr { kind: ExprKind::Const(Datum::Int4(to)), .. }, ..] => {
                Some(f64::from(*to) - f64::from(*from) + 1.0)
            }
            _ => None,
        };
    }
    match env.internal_symbol(support).filter(|_| support != 0)? {
        "generate_series_int4_support" | "generate_series_int8_support" => series(args, |v| match v {
            Datum::Int4(n) => Some(f64::from(*n)),
            Datum::Int8(n) => Some(*n as f64),
            _ => None,
        }),
        "generate_series_numeric_support" => numeric_series(args),
        "generate_series_timestamp_support" => series(args, |v| match v {
            // An infinite bound or step gives no estimate (PG keeps the declared row count).
            Datum::Timestamp(t) | Datum::TimestampTz(t) => (*t != i64::MIN && *t != i64::MAX).then_some(*t as f64),
            // PG `interval_to_double`-style: a month counts as 30 days.
            Datum::Interval(i) if i.micros != i64::MIN && i.micros != i64::MAX => Some((f64::from(i.months) * 30.0 + f64::from(i.days)) * DAY_MICROS + i.micros as f64),
            _ => None,
        }),
        "array_unnest_support" => match args {
            [array] => Some(array_length(array)),
            _ => None,
        },
        _ => None,
    }
}

/// `generate_series(start, finish [, step])` over constants.
fn series(args: &[BoundExpr], number: impl Fn(&Datum) -> Option<f64>) -> Option<f64> {
    let (start, finish) = (args.first()?, args.get(1)?);
    let bounds = [Some(start), Some(finish), args.get(2)];
    if bounds.iter().flatten().any(|e| matches!(&e.kind, ExprKind::Const(Datum::Null))) {
        return Some(0.0);
    }
    let value = |e: &BoundExpr| match &e.kind {
        ExprKind::Const(v) => number(v),
        _ => None,
    };
    let step = args.get(2).map_or(Some(1.0), value)?;
    let (start, finish) = (value(start)?, value(finish)?);
    // A step of zero is an error at run time.
    (step != 0.0).then(|| ((finish - start + step) / step).floor())
}

/// `series` for numeric bounds, which counts before it rounds to `f64` as PostgreSQL does.
fn numeric_series(args: &[BoundExpr]) -> Option<f64> {
    let (start, finish) = (args.first()?, args.get(1)?);
    if args.iter().any(|e| matches!(&e.kind, ExprKind::Const(Datum::Null))) {
        return Some(0.0);
    }
    let value = |e: &BoundExpr| match &e.kind {
        ExprKind::Const(Datum::Numeric(n)) if n.is_finite() => Some(n.clone()),
        _ => None,
    };
    let one = Numeric::from_i64(1);
    let step = args.get(2).map_or(Some(one.clone()), value)?;
    // A step of zero fails to divide here and is an error at run time.
    let steps = div_trunc(&sub(&value(finish)?, &value(start)?).ok()?, &step).ok()?;
    let count = add(&steps, &one).ok()?;
    if sign(&count).ok()? == Numeric::from_i64(-1) {
        return Some(0.0);
    }
    // A count beyond `f64` is beyond the largest row estimate too.
    Some(to_f64(&count).unwrap_or(f64::INFINITY).min(MAX_ROWS))
}

/// PG `estimate_array_length`.
fn array_length(e: &BoundExpr) -> f64 {
    match &e.kind {
        ExprKind::Const(Datum::Null) => 0.0,
        ExprKind::Const(Datum::Array(a)) => a.items.len() as f64,
        ExprKind::Array(a) if !a.multidims => a.elements.len() as f64,
        _ => 10.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_types::TypeId;

    fn int4(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    #[test]
    fn a_series_of_constants_is_counted() {
        let number = |v: &Datum| if let Datum::Int4(n) = v { Some(f64::from(*n)) } else { None };
        assert_eq!(series(&[int4(1), int4(200)], number), Some(200.0));
        assert_eq!(series(&[int4(1), int4(10), int4(3)], number), Some(4.0));
        assert_eq!(series(&[int4(1), int4(10), int4(0)], number), None);
        assert_eq!(series(&[int4(1), BoundExpr::null(TypeId::INT4)], number), Some(0.0));
        assert_eq!(series(&[], number), None);
    }

    #[test]
    fn a_numeric_series_is_counted_before_it_is_rounded() {
        let n = |v: i64| BoundExpr::constant(Datum::Numeric(Numeric::from_i64(v)), TypeId::NUMERIC);
        // The bounds are the same `f64`.
        assert_eq!(numeric_series(&[n(i64::MAX - 999), n(i64::MAX)]), Some(1000.0));
        assert_eq!(numeric_series(&[n(1), n(10), n(2)]), Some(5.0));
        assert_eq!(numeric_series(&[n(10), n(1), n(-3)]), Some(4.0));
        assert_eq!(numeric_series(&[n(10), n(1), n(2)]), Some(0.0));
        assert_eq!(numeric_series(&[n(1), n(10), n(0)]), None);
        assert_eq!(numeric_series(&[n(1), BoundExpr::null(TypeId::NUMERIC)]), Some(0.0));
    }
}
