use super::*;
use crate::catalog_data;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;
use crate::numeric::io::format_numeric;
use crate::registry;

/// Run one aggregate over `rows` (one `Vec<Datum>` per input row) and return the final datum.
fn run(oid: u32, arg_types: Vec<TypeId>, rows: Vec<Vec<Datum>>) -> Datum {
    let agg = catalog_data::builtin_aggregate(oid).expect("aggregate row");
    let spec = AggSpec { agg_oid: oid, arg_types, result_type: TypeId::NUMERIC, direct_args: Vec::new(), sort_orders: Vec::new() };
    let sess = TestSession::default();
    let io = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &io,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::NUMERIC,
        collation: 0,
    };
    let mut st = make(agg, &spec, &ctx).expect("make");
    for r in &rows {
        st.transition(r, &ctx).expect("transition");
    }
    st.finalize(&ctx).expect("finalize")
}

fn numeric_text(d: &Datum) -> String {
    match d {
        Datum::Numeric(n) => format_numeric(n).expect("format"),
        other => panic!("expected numeric, got {:?}", other),
    }
}

fn int4_rows(vals: &[i32]) -> Vec<Vec<Datum>> {
    vals.iter().map(|v| vec![Datum::Int4(*v)]).collect()
}

#[test]
fn stddev_and_variance_oracle_values() {
    // stddev(int4) = 2155 (numeric_poly_stddev_samp); variance(int4) = 2149.
    let d = run(2155, vec![TypeId::INT4], int4_rows(&[1, 2, 4]));
    assert_eq!(numeric_text(&d), "1.5275252316519467");
    let d = run(2149, vec![TypeId::INT4], int4_rows(&[1, 2, 4]));
    assert_eq!(numeric_text(&d), "2.3333333333333333");
}

#[test]
fn var_pop_of_one_row_is_zero_and_samp_is_null() {
    let d = run(2723, vec![TypeId::NUMERIC], vec![vec![Datum::Numeric(Numeric::from_i64(5))]]);
    assert_eq!(numeric_text(&d), "0");
    let d = run(2153, vec![TypeId::NUMERIC], vec![vec![Datum::Numeric(Numeric::from_i64(5))]]);
    assert_eq!(d, Datum::Null);
}

#[test]
fn zero_rows_is_null() {
    assert_eq!(run(2149, vec![TypeId::INT4], Vec::new()), Datum::Null);
    assert_eq!(run(2723, vec![TypeId::NUMERIC], Vec::new()), Datum::Null);
}

#[test]
fn nulls_are_skipped_and_nan_propagates() {
    let rows = vec![vec![Datum::Int4(1)], vec![Datum::Null], vec![Datum::Int4(2)], vec![Datum::Int4(4)]];
    let d = run(2155, vec![TypeId::INT4], rows);
    assert_eq!(numeric_text(&d), "1.5275252316519467");
    let rows = vec![
        vec![Datum::Numeric(Numeric::from_i64(1))],
        vec![Datum::Numeric(Numeric::NaN)],
    ];
    assert_eq!(run(2153, vec![TypeId::NUMERIC], rows), Datum::Numeric(Numeric::NaN));
}

#[test]
fn stddev_pop_float8() {
    let rows = vec![vec![Datum::Float8(1.0)], vec![Datum::Float8(2.0)], vec![Datum::Float8(4.0)]];
    match run(2728, vec![TypeId::FLOAT8], rows) {
        Datum::Float8(v) => assert!((v - 1.247219128924647).abs() < 1e-12, "got {}", v),
        other => panic!("expected float8, got {:?}", other),
    }
}

#[test]
fn corr_and_regr_slope_of_scaled_values() {
    let rows: Vec<Vec<Datum>> = [1.0f64, 2.0, 4.0]
        .iter()
        .map(|x| vec![Datum::Float8(x * 2.0), Datum::Float8(*x)])
        .collect();
    match run(2829, vec![TypeId::FLOAT8, TypeId::FLOAT8], rows.clone()) {
        Datum::Float8(v) => assert!((v - 1.0).abs() < 1e-12, "corr {}", v),
        other => panic!("expected float8, got {:?}", other),
    }
    assert_eq!(run(2825, vec![TypeId::FLOAT8, TypeId::FLOAT8], rows), Datum::Float8(2.0));
}

#[test]
fn regr_count_skips_pairs_with_null() {
    let rows = vec![
        vec![Datum::Float8(1.0), Datum::Float8(1.0)],
        vec![Datum::Null, Datum::Float8(2.0)],
        vec![Datum::Float8(3.0), Datum::Null],
    ];
    assert_eq!(run(2818, vec![TypeId::FLOAT8, TypeId::FLOAT8], rows), Datum::Int8(1));
    assert_eq!(run(2818, vec![TypeId::FLOAT8, TypeId::FLOAT8], Vec::new()), Datum::Int8(0));
}

#[test]
fn regr_on_empty_input_is_null() {
    assert_eq!(run(2825, vec![TypeId::FLOAT8, TypeId::FLOAT8], Vec::new()), Datum::Null);
    assert_eq!(run(2827, vec![TypeId::FLOAT8, TypeId::FLOAT8], Vec::new()), Datum::Null);
}

#[test]
fn sqrt_numeric_rounds_half_up() {
    // sqrt(2) = 1.41421356237..., to 4 places -> 1.4142; sqrt(0.0625) = 0.25 exactly.
    let two = Numeric::Finite(BigDecimal::from(2i64));
    assert_eq!(format_numeric(&sqrt_numeric(&two, 4).unwrap()).unwrap(), "1.4142");
    let q = Numeric::Finite(BigDecimal::new(BigInt::from(625u32), 4));
    assert_eq!(format_numeric(&sqrt_numeric(&q, 4).unwrap()).unwrap(), "0.2500");
}
