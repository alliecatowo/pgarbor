use super::*;
use crate::context::{NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use pgarbor_sql::ir::{CaseArm, OpRef, SubLinkKind};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::context::IoConfig;
use std::cell::Cell;

/// Evaluate `e` over `row` with `params` as the bound parameter values.
fn run_with(e: &BoundExpr, row: &[Datum], params: Vec<Datum>) -> Result<Datum> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let mut se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    se.params = params;
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    eval(&mut ex, e, row)
}

fn run(e: &BoundExpr) -> Result<Datum> {
    run_with(e, &[], Vec::new())
}

fn i4(v: i32) -> BoundExpr {
    BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
}
fn b(v: bool) -> BoundExpr {
    BoundExpr::bool_const(v)
}
fn null_b() -> BoundExpr {
    BoundExpr::null(TypeId::BOOL)
}
fn null_i4() -> BoundExpr {
    BoundExpr::null(TypeId::INT4)
}
/// Fails when evaluated: slot 99 does not exist in the empty test row.
fn boom_b() -> BoundExpr {
    BoundExpr::input_ref(99, TypeId::BOOL)
}
fn boom_i4() -> BoundExpr {
    BoundExpr::input_ref(99, TypeId::INT4)
}
fn minmax(greatest: bool, args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::MinMax(Box::new(MinMaxExpr { greatest, args })), TypeId::INT4)
}
fn null_test(arg: BoundExpr, is_null: bool, row_semantics: bool) -> BoundExpr {
    BoundExpr::new(ExprKind::NullTest(Box::new(NullTest { arg, is_null, row_semantics })), TypeId::BOOL)
}
fn eq_op() -> OpRef {
    OpRef { op: 96, proc: 65, name: "=".to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 }
}

#[test]
fn and_or_not_three_valued_with_short_circuit() {
    assert_eq!(run(&BoundExpr::and_all(vec![b(false), boom_b()])).unwrap(), Datum::Bool(false));
    assert_eq!(run(&BoundExpr::and_all(vec![null_b(), b(false)])).unwrap(), Datum::Bool(false));
    assert_eq!(run(&BoundExpr::and_all(vec![null_b(), b(true)])).unwrap(), Datum::Null);
    assert_eq!(run(&BoundExpr::or_all(vec![null_b(), b(true)])).unwrap(), Datum::Bool(true));
    assert_eq!(run(&BoundExpr::or_all(vec![b(true), boom_b()])).unwrap(), Datum::Bool(true));
    assert_eq!(run(&BoundExpr::or_all(vec![b(false), null_b()])).unwrap(), Datum::Null);
    assert_eq!(run(&BoundExpr::not(null_b())).unwrap(), Datum::Null);
    assert_eq!(run(&BoundExpr::not(b(false))).unwrap(), Datum::Bool(true));
    // TRUE AND <erroring> must evaluate the erroring argument and fail.
    assert!(run(&BoundExpr::and_all(vec![b(true), boom_b()])).is_err());
}

#[test]
fn case_first_match_is_lazy() {
    let e = BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr {
            arg: None,
            arms: vec![
                CaseArm { cond: b(true), result: i4(1) },
                CaseArm { cond: boom_b(), result: boom_i4() },
            ],
            default: None,
        })),
        TypeId::INT4,
    );
    assert_eq!(run(&e).unwrap(), Datum::Int4(1));
}

#[test]
fn case_without_match_uses_default_or_null() {
    let arm = CaseArm { cond: b(false), result: i4(1) };
    let with_default = BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr { arg: None, arms: vec![arm.clone()], default: Some(Box::new(i4(9))) })),
        TypeId::INT4,
    );
    assert_eq!(run(&with_default).unwrap(), Datum::Int4(9));
    let no_default = BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr { arg: None, arms: vec![arm], default: None })),
        TypeId::INT4,
    );
    assert_eq!(run(&no_default).unwrap(), Datum::Null);
}

#[test]
fn simple_case_reads_case_test_value() {
    let test_val = BoundExpr::new(ExprKind::CaseTestValue, TypeId::BOOL);
    let cond = BoundExpr::new(
        ExprKind::BooleanTest(Box::new(BooleanTest { arg: test_val, test: BoolTestKind::IsTrue })),
        TypeId::BOOL,
    );
    let e = BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr {
            arg: Some(Box::new(b(true))),
            arms: vec![CaseArm { cond, result: i4(7) }],
            default: Some(Box::new(i4(0))),
        })),
        TypeId::INT4,
    );
    assert_eq!(run(&e).unwrap(), Datum::Int4(7));
}

#[test]
fn case_test_value_outside_case_is_error() {
    let e = BoundExpr::new(ExprKind::CaseTestValue, TypeId::BOOL);
    assert!(run(&e).is_err());
}

#[test]
fn coalesce_stops_at_first_non_null() {
    let e = BoundExpr::new(ExprKind::Coalesce(vec![null_i4(), i4(2), boom_i4()]), TypeId::INT4);
    assert_eq!(run(&e).unwrap(), Datum::Int4(2));
}

#[test]
fn nullif_null_left_skips_right() {
    let e = BoundExpr::new(
        ExprKind::NullIf(Box::new(NullIfExpr { left: null_i4(), right: boom_i4(), eq: eq_op() })),
        TypeId::INT4,
    );
    assert_eq!(run(&e).unwrap(), Datum::Null);
}

#[test]
fn greatest_least_ignore_nulls() {
    assert_eq!(run(&minmax(true, vec![i4(1), null_i4(), i4(3)])).unwrap(), Datum::Int4(3));
    assert_eq!(run(&minmax(true, vec![null_i4(), null_i4()])).unwrap(), Datum::Null);
    assert_eq!(run(&minmax(false, vec![i4(3), null_i4(), i4(1)])).unwrap(), Datum::Int4(1));
}

#[test]
fn null_tests_scalar_and_row_semantics() {
    assert_eq!(run(&null_test(null_i4(), true, false)).unwrap(), Datum::Bool(true));
    assert_eq!(run(&null_test(i4(1), true, false)).unwrap(), Datum::Bool(false));
    assert_eq!(run(&null_test(i4(1), false, false)).unwrap(), Datum::Bool(true));
    // ROW(1, NULL): neither IS NULL nor IS NOT NULL.
    let row = BoundExpr::constant(Datum::record(vec![Datum::Int4(1), Datum::Null]), TypeId::RECORD);
    assert_eq!(run(&null_test(row.clone(), true, true)).unwrap(), Datum::Bool(false));
    assert_eq!(run(&null_test(row, false, true)).unwrap(), Datum::Bool(false));
    // ROW(NULL, NULL) IS NULL is true.
    let all_null = BoundExpr::constant(Datum::record(vec![Datum::Null, Datum::Null]), TypeId::RECORD);
    assert_eq!(run(&null_test(all_null, true, true)).unwrap(), Datum::Bool(true));
}

#[test]
fn boolean_tests_never_return_null() {
    let t = |arg: BoundExpr, test: BoolTestKind| {
        BoundExpr::new(ExprKind::BooleanTest(Box::new(BooleanTest { arg, test })), TypeId::BOOL)
    };
    assert_eq!(run(&t(null_b(), BoolTestKind::IsUnknown)).unwrap(), Datum::Bool(true));
    assert_eq!(run(&t(null_b(), BoolTestKind::IsNotTrue)).unwrap(), Datum::Bool(true));
    assert_eq!(run(&t(null_b(), BoolTestKind::IsFalse)).unwrap(), Datum::Bool(false));
    assert_eq!(run(&t(b(true), BoolTestKind::IsNotUnknown)).unwrap(), Datum::Bool(true));
}

#[test]
fn distinct_from_treats_nulls_as_equal() {
    let d = |left: BoundExpr, right: BoundExpr, negated: bool| {
        BoundExpr::new(
            ExprKind::DistinctFrom(Box::new(DistinctFrom { left, right, eq: eq_op(), negated })),
            TypeId::BOOL,
        )
    };
    assert_eq!(run(&d(i4(1), null_i4(), false)).unwrap(), Datum::Bool(true));
    assert_eq!(run(&d(null_i4(), null_i4(), false)).unwrap(), Datum::Bool(false));
    assert_eq!(run(&d(null_i4(), null_i4(), true)).unwrap(), Datum::Bool(true));
    assert_eq!(run(&d(i4(1), i4(2), true)).unwrap(), Datum::Bool(false));
}

#[test]
fn param_beyond_supplied_values_is_08p01() {
    let p2 = BoundExpr::param(2, TypeId::INT4);
    let err = run_with(&p2, &[], vec![Datum::Int4(1)]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "08P01");
    assert_eq!(err.message, "bind message supplies 1 parameters, but prepared statement requires 2");
    let p1 = BoundExpr::param(1, TypeId::INT4);
    assert_eq!(run_with(&p1, &[], vec![Datum::Int4(9)]).unwrap(), Datum::Int4(9));
}

#[test]
fn grouping_reads_mask_slot() {
    // GROUPING(k0, k1) with k1 not grouped (mask bit 1 set): 0*2 + 1 = 1.
    let g = BoundExpr::new(
        ExprKind::Grouping(Box::new(GroupingExpr { args: vec![0, 1], exprs: Vec::new(), mask_slot: Some(0), levels_up: 0 })),
        TypeId::INT4,
    );
    assert_eq!(run_with(&g, &[Datum::Int8(0b10)], Vec::new()).unwrap(), Datum::Int4(1));
    let unresolved = BoundExpr::new(
        ExprKind::Grouping(Box::new(GroupingExpr { args: vec![0], exprs: Vec::new(), mask_slot: None, levels_up: 0 })),
        TypeId::INT4,
    );
    assert_eq!(run(&unresolved).unwrap_err().sqlstate.code(), "XX000");
}

#[test]
fn bind_time_nodes_are_internal_errors() {
    let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    assert_eq!(run(&col).unwrap_err().sqlstate.code(), "XX000");
    let sp = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::INT4,
    );
    assert_eq!(run(&sp).unwrap_err().sqlstate.code(), "XX000");
}

#[test]
fn current_schema_and_user_are_text_or_null() {
    let cs = BoundExpr::new(ExprKind::SqlValue(SqlValueOp::CurrentSchema), TypeId::NAME);
    assert!(matches!(run(&cs), Ok(Datum::Text(_)) | Ok(Datum::Null)));
    let cu = BoundExpr::new(ExprKind::SqlValue(SqlValueOp::CurrentUser), TypeId::NAME);
    assert!(matches!(run(&cu), Ok(Datum::Text(_))));
    let cc = BoundExpr::new(ExprKind::SqlValue(SqlValueOp::CurrentCatalog), TypeId::NAME);
    assert!(matches!(run(&cc), Ok(Datum::Text(_))));
}

#[test]
fn standalone_evaluates_constants_and_rejects_bind_nodes() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    assert_eq!(eval_standalone(&mut cx, &i4(5), &[]).unwrap(), Datum::Int4(5));
    let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    assert!(eval_standalone(&mut cx, &col, &[]).is_err());
}

#[test]
fn nullif_equal_values_is_null() {
    let e = BoundExpr::new(
        ExprKind::NullIf(Box::new(NullIfExpr { left: i4(1), right: i4(1), eq: eq_op() })),
        TypeId::INT4,
    );
    assert_eq!(run(&e).unwrap(), Datum::Null);
}

#[test]
fn current_date_is_a_date() {
    let e = BoundExpr::new(ExprKind::SqlValue(SqlValueOp::CurrentDate), TypeId::DATE);
    assert!(matches!(run(&e), Ok(Datum::Date(_))));
}
