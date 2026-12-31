use super::super::SortOrder;
use super::*;
use crate::context::{IoConfig, TestSession};
use crate::oids;
use crate::registry::builtin_env;
use pgarbor_common::Oid;

fn ctx<'a>(io: &'a IoConfig, s: &'a TestSession, types: &'a [TypeId]) -> FuncCtx<'a> {
    FuncCtx { env: builtin_env(), io, session: s, arg_types: types, result_type: TypeId::UNKNOWN, collation: 0 }
}

fn run(oid: Oid, sort: &[TypeId], rt: TypeId, direct: Vec<Datum>, rows: Vec<Vec<Datum>>) -> Result<Datum> {
    let asc = sort.iter().map(|_| SortOrder { descending: false, nulls_first: false, collation: 0 }).collect();
    run_ordered(oid, sort, rt, direct, rows, asc)
}

fn run_ordered(
    oid: Oid,
    sort: &[TypeId],
    rt: TypeId,
    direct: Vec<Datum>,
    rows: Vec<Vec<Datum>>,
    sort_orders: Vec<SortOrder>,
) -> Result<Datum> {
    let io = IoConfig::default();
    let s = TestSession::default();
    let spec = AggSpec { agg_oid: oid, arg_types: sort.to_vec(), result_type: rt, direct_args: direct, sort_orders };
    let c = ctx(&io, &s, sort);
    let mut st = crate::agg::make_aggregate(&spec, &c)?;
    for r in &rows {
        st.transition(r, &c)?;
    }
    st.finalize(&c)
}

fn f8s(vals: &[f64]) -> Vec<Vec<Datum>> {
    vals.iter().map(|v| vec![Datum::Float8(*v)]).collect()
}

fn i4s(vals: &[i32]) -> Vec<Vec<Datum>> {
    vals.iter().map(|v| vec![Datum::Int4(*v)]).collect()
}

#[test]
fn cont_median_of_1_2_4_is_2() {
    let r = run(3974, &[TypeId::FLOAT8], TypeId::FLOAT8, vec![Datum::Float8(0.5)], f8s(&[1.0, 2.0, 4.0]));
    assert_eq!(r.ok(), Some(Datum::Float8(2.0)));
}

#[test]
fn disc_median_of_1_2_4_is_2() {
    let r = run(3972, &[TypeId::INT4], TypeId::INT4, vec![Datum::Float8(0.5)], i4s(&[1, 2, 4]));
    assert_eq!(r.ok(), Some(Datum::Int4(2)));
}

#[test]
fn disc_ignores_nulls() {
    let rows = vec![vec![Datum::Null], vec![Datum::Int4(1)], vec![Datum::Int4(2)], vec![Datum::Int4(4)]];
    let r = run(3972, &[TypeId::INT4], TypeId::INT4, vec![Datum::Float8(0.5)], rows);
    assert_eq!(r.ok(), Some(Datum::Int4(2)));
}

#[test]
fn null_fraction_gives_null() {
    let r = run(3972, &[TypeId::INT4], TypeId::INT4, vec![Datum::Null], i4s(&[1, 2]));
    assert_eq!(r.ok(), Some(Datum::Null));
}

#[test]
fn no_rows_gives_null() {
    let r = run(3974, &[TypeId::FLOAT8], TypeId::FLOAT8, vec![Datum::Float8(0.5)], Vec::new());
    assert_eq!(r.ok(), Some(Datum::Null));
}

#[test]
fn percentile_out_of_range_is_22003() {
    let r = run(3974, &[TypeId::FLOAT8], TypeId::FLOAT8, vec![Datum::Float8(1.5)], f8s(&[1.0]));
    match r {
        Err(e) => {
            assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
            assert_eq!(e.message, "percentile value 1.5 is not between 0 and 1");
        }
        Ok(v) => panic!("expected error, got {v:?}"),
    }
}

#[test]
fn disc_array_of_fractions() {
    let param = Datum::array(Array {
        elem: oids::FLOAT8,
        dims: vec![(2, 1)],
        items: vec![Datum::Float8(0.0), Datum::Float8(1.0)],
    });
    let r = run(3978, &[TypeId::FLOAT8], TypeId::of(oids::FLOAT8_ARRAY), vec![param], f8s(&[1.0, 2.0, 4.0]));
    let expected = Datum::array(Array {
        elem: oids::FLOAT8,
        dims: vec![(2, 1)],
        items: vec![Datum::Float8(1.0), Datum::Float8(4.0)],
    });
    assert_eq!(r.ok(), Some(expected));
}

#[test]
fn mode_of_1_2_2_3_is_2() {
    let r = run(3984, &[TypeId::INT4], TypeId::INT4, Vec::new(), i4s(&[1, 2, 2, 3]));
    assert_eq!(r.ok(), Some(Datum::Int4(2)));
}

#[test]
fn mode_tie_takes_first_in_sort_order() {
    let r = run(3984, &[TypeId::INT4], TypeId::INT4, Vec::new(), i4s(&[1, 1, 2, 2]));
    assert_eq!(r.ok(), Some(Datum::Int4(1)));
}

#[test]
fn hypothetical_rank_ascending() {
    let r = run(3986, &[TypeId::INT4], TypeId::INT8, vec![Datum::Int4(2)], i4s(&[1, 2, 2, 4]));
    assert_eq!(r.ok(), Some(Datum::Int8(2)));
}

#[test]
fn hypothetical_dense_rank_ascending() {
    let r = run(3992, &[TypeId::INT4], TypeId::INT8, vec![Datum::Int4(3)], i4s(&[1, 2, 2, 4]));
    assert_eq!(r.ok(), Some(Datum::Int8(3)));
}

#[test]
fn hypothetical_percent_rank_and_cume_dist() {
    let pr = run(3988, &[TypeId::INT4], TypeId::FLOAT8, vec![Datum::Int4(2)], i4s(&[1, 2, 2, 4]));
    assert_eq!(pr.ok(), Some(Datum::Float8(0.25)));
    let cd = run(3990, &[TypeId::INT4], TypeId::FLOAT8, vec![Datum::Int4(2)], i4s(&[1, 2, 2, 4]));
    assert_eq!(cd.ok(), Some(Datum::Float8(0.8)));
}

#[test]
fn hypothetical_rank_descending_input() {
    let desc = vec![SortOrder { descending: true, nulls_first: false, collation: 0 }];
    let r = run_ordered(3986, &[TypeId::INT4], TypeId::INT8, vec![Datum::Int4(2)], i4s(&[4, 2, 2, 1]), desc);
    assert_eq!(r.ok(), Some(Datum::Int8(2)));
}

#[test]
fn hypothetical_no_rows() {
    let r = run(3986, &[TypeId::INT4], TypeId::INT8, vec![Datum::Int4(2)], Vec::new());
    assert_eq!(r.ok(), Some(Datum::Int8(1)));
    let c = run(3990, &[TypeId::INT4], TypeId::FLOAT8, vec![Datum::Int4(2)], Vec::new());
    assert_eq!(c.ok(), Some(Datum::Float8(1.0)));
}

#[test]
fn cont_interval_midpoint() {
    let rows = vec![
        vec![Datum::Interval(Interval::new(0, 0, 0))],
        vec![Datum::Interval(Interval::new(0, 0, 10))],
    ];
    let r = run(3976, &[TypeId::INTERVAL], TypeId::INTERVAL, vec![Datum::Float8(0.5)], rows);
    assert_eq!(r.ok(), Some(Datum::Interval(Interval::new(0, 0, 5))));
}

#[test]
fn fmt_g_matches_c_printf() {
    assert_eq!(fmt_g(1.5), "1.5");
    assert_eq!(fmt_g(2.0), "2");
    assert_eq!(fmt_g(1e-5), "1e-05");
    assert_eq!(fmt_g(0.0001), "0.0001");
    assert_eq!(fmt_g(1e20), "1e+20");
    assert_eq!(fmt_g(f64::NAN), "NaN");
}

#[test]
fn hypothetical_multi_column_rank_and_peers() {
    let sort = [TypeId::INT4, TypeId::TEXT];
    let orders = vec![
        SortOrder { descending: false, nulls_first: false, collation: 0 },
        SortOrder { descending: true, nulls_first: true, collation: 0 },
    ];
    // Sorted by (col1 ASC NULLS LAST, col2 DESC NULLS FIRST):
    // (1, NULL), (1, 'b'), (1, 'a'), (2, 'b'), (2, 'b')
    let rows = vec![
        vec![Datum::Int4(1), Datum::Null],
        vec![Datum::Int4(1), Datum::text("b")],
        vec![Datum::Int4(1), Datum::text("a")],
        vec![Datum::Int4(2), Datum::text("b")],
        vec![Datum::Int4(2), Datum::text("b")],
    ];
    let hypo = vec![Datum::Int4(2), Datum::text("b")];
    assert_eq!(
        run_ordered(3986, &sort, TypeId::INT8, hypo.clone(), rows.clone(), orders.clone()).ok(),
        Some(Datum::Int8(4))
    );
    assert_eq!(
        run_ordered(3992, &sort, TypeId::INT8, hypo.clone(), rows.clone(), orders.clone()).ok(),
        Some(Datum::Int8(4))
    );
    assert_eq!(
        run_ordered(3988, &sort, TypeId::FLOAT8, hypo.clone(), rows.clone(), orders.clone()).ok(),
        Some(Datum::Float8(3.0 / 5.0))
    );
    assert_eq!(
        run_ordered(3990, &sort, TypeId::FLOAT8, hypo, rows, orders).ok(),
        Some(Datum::Float8(6.0 / 6.0))
    );
}

#[test]
fn hypothetical_mismatched_arity_is_internal_error() {
    let err = run(
        3986,
        &[TypeId::INT4, TypeId::TEXT],
        TypeId::INT8,
        vec![Datum::Int4(1)],
        Vec::new(),
    )
    .expect_err("mismatched arity must fail");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
}
