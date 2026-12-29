use super::*;
use std::cell::Cell;

use pgarbor_sql::ir::FuncCallExpr;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

/// OID of `generate_series(integer, integer)` (contracts/reference/pg18/pg_proc.csv).
const GENERATE_SERIES_INT4: u32 = 1067;
/// OID of `unnest(anyarray)` (contracts/reference/pg18/pg_proc.csv).
const UNNEST_ANYARRAY: u32 = 2331;

fn int4(v: i32) -> BoundExpr {
    BoundExpr { kind: ExprKind::Const(Datum::Int4(v)), ty: TypeId::INT4, collation: 0 }
}

fn null_of(ty: TypeId) -> BoundExpr {
    BoundExpr { kind: ExprKind::Const(Datum::Null), ty, collation: 0 }
}

fn srf(oid: u32, name: &str, args: Vec<BoundExpr>, ty: TypeId) -> BoundExpr {
    BoundExpr {
        kind: ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: oid,
            name: name.to_string(),
            args,
            variadic: false,
            retset: true,
            volatility: Volatility::Immutable,
            strict: true,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation: 0,
            packed_arg: false, written_args: None,
        })),
        ty,
        collation: 0,
    }
}

fn gen_series(a: i32, b: i32) -> BoundExpr {
    srf(GENERATE_SERIES_INT4, "generate_series", vec![int4(a), int4(b)], TypeId::INT4)
}

/// Input of exactly one empty row (a source for ProjectSet tests).
struct OneRow {
    done: bool,
}

impl RowSource for OneRow {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        Ok(Some(Vec::new()))
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.done = false;
        Ok(())
    }
}

fn with_ex<T>(f: impl FnOnce(&mut Executor) -> T) -> T {
    let mut txn = MemTxn::new();
    let cell = Cell::new(1u128);
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
    let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &cell, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn drain(op: &mut impl RowSource, ex: &mut Executor) -> Vec<Row> {
    let mut out = Vec::new();
    while let Some(r) = op.next(ex).expect("next row") {
        out.push(r);
    }
    out
}

fn func_scan(funcs: Vec<FunctionItem>, with_ordinality: bool) -> FunctionScanOp {
    let can_fast_series = !with_ordinality
        && matches!(funcs.as_slice(), [f] if f.columns.len() == 1
            && matches!(&f.expr.kind, ExprKind::FuncCall(c) if FastIntSeries::matches(c, f.expr.ty)));
    FunctionScanOp {
        funcs,
        with_ordinality,
        filter: None,
        iters: None,
        fast_series: None,
        can_fast_series,
        done: false,
        ordinal: 0,
        store: None,
        keep_results: Vec::new(),
        results: Vec::new(),
        ticks: 0,
        trail: None,
    }
}

fn item(expr: BoundExpr) -> FunctionItem {
    FunctionItem { expr, columns: vec![TypeId::INT4], names: vec!["x".to_string()] }
}

#[test]
fn project_set_lock_step_pads_with_null() {
    with_ex(|ex| {
        let mut op = ProjectSetOp {
            input: Box::new(OneRow { done: false }),
            exprs: prepare_items(&[gen_series(1, 3), gen_series(1, 2)], 0).expect("items"),
            slots: None,
            done: false,
            ticks: 0,
        };
        let rows = drain(&mut op, ex);
        assert_eq!(
            rows,
            vec![
                vec![Datum::Int4(1), Datum::Int4(1)],
                vec![Datum::Int4(2), Datum::Int4(2)],
                vec![Datum::Int4(3), Datum::Null],
            ]
        );
    });
}

#[test]
fn project_set_repeats_non_set_expression() {
    with_ex(|ex| {
        let mut op = ProjectSetOp {
            input: Box::new(OneRow { done: false }),
            exprs: prepare_items(&[int4(7), gen_series(1, 2)], 0).expect("items"),
            slots: None,
            done: false,
            ticks: 0,
        };
        let rows = drain(&mut op, ex);
        assert_eq!(rows, vec![vec![Datum::Int4(7), Datum::Int4(1)], vec![Datum::Int4(7), Datum::Int4(2)]]);
    });
}

#[test]
fn project_set_unnest_of_null_array_yields_no_rows() {
    with_ex(|ex| {
        let arr_ty = TypeId::INT4_ARRAY;
        let mut op = ProjectSetOp {
            input: Box::new(OneRow { done: false }),
            exprs: prepare_items(&[srf(UNNEST_ANYARRAY, "unnest", vec![null_of(arr_ty)], TypeId::INT4)], 0).expect("items"),
            slots: None,
            done: false,
            ticks: 0,
        };
        assert!(drain(&mut op, ex).is_empty());
    });
}

#[test]
fn function_scan_rows_from_pads_with_null() {
    with_ex(|ex| {
        let mut op = func_scan(vec![item(gen_series(1, 3)), item(gen_series(1, 2))], false);
        let rows = drain(&mut op, ex);
        assert_eq!(
            rows,
            vec![
                vec![Datum::Int4(1), Datum::Int4(1)],
                vec![Datum::Int4(2), Datum::Int4(2)],
                vec![Datum::Int4(3), Datum::Null],
            ]
        );
    });
}

#[test]
fn function_scan_with_ordinality_numbers_rows() {
    with_ex(|ex| {
        let mut op = func_scan(vec![item(gen_series(1, 2))], true);
        let rows = drain(&mut op, ex);
        assert_eq!(
            rows,
            vec![vec![Datum::Int4(1), Datum::Int8(1)], vec![Datum::Int4(2), Datum::Int8(2)]]
        );
    });
}

#[test]
fn function_scan_strict_null_argument_yields_no_rows() {
    with_ex(|ex| {
        let call = srf(GENERATE_SERIES_INT4, "generate_series", vec![null_of(TypeId::INT4), int4(3)], TypeId::INT4);
        let mut op = func_scan(vec![item(call)], false);
        assert!(drain(&mut op, ex).is_empty());
    });
}

#[test]
fn function_scan_rescan_restarts_and_resets_ordinality() {
    with_ex(|ex| {
        let mut op = func_scan(vec![item(gen_series(1, 2))], true);
        let first = drain(&mut op, ex);
        op.rescan(ex, &[]).expect("rescan");
        let second = drain(&mut op, ex);
        assert_eq!(first, second);
        assert_eq!(second.len(), 2);
    });
}

#[test]
fn fast_int_series_matches_semantics_for_int4_int8_null_zero_step_and_overflow() {
    with_ex(|ex| {
        // ProjectSet single-slot fast path (int4).
        let mut op = ProjectSetOp {
            input: Box::new(OneRow { done: false }),
            exprs: prepare_items(&[gen_series(1, 4)], 0).expect("items"),
            slots: None,
            done: false,
            ticks: 0,
        };
        assert_eq!(
            drain(&mut op, ex),
            vec![
                vec![Datum::Int4(1)],
                vec![Datum::Int4(2)],
                vec![Datum::Int4(3)],
                vec![Datum::Int4(4)],
            ]
        );
        // Overflow stops cleanly without error.
        let ovf = srf(1067, "generate_series", vec![int4(i32::MAX - 1), int4(i32::MAX)], TypeId::INT4);
        let mut op = func_scan(vec![item(ovf)], false);
        assert_eq!(
            drain(&mut op, ex),
            vec![vec![Datum::Int4(i32::MAX - 1)], vec![Datum::Int4(i32::MAX)]]
        );
        // int8 with negative step.
        let int8_expr = |v| BoundExpr { kind: ExprKind::Const(Datum::Int8(v)), ty: TypeId::INT8, collation: 0 };
        let desc = srf(1068, "generate_series", vec![int8_expr(5), int8_expr(1), int8_expr(-2)], TypeId::INT8);
        let mut op = func_scan(vec![FunctionItem { expr: desc, columns: vec![TypeId::INT8], names: vec!["x".into()] }], false);
        assert_eq!(
            drain(&mut op, ex),
            vec![vec![Datum::Int8(5)], vec![Datum::Int8(3)], vec![Datum::Int8(1)]]
        );
        // Zero step returns 22023.
        let zero = srf(1066, "generate_series", vec![int4(1), int4(3), int4(0)], TypeId::INT4);
        let mut op = func_scan(vec![item(zero)], false);
        let err = op.next(ex).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, "step size cannot equal zero");
        // NULL arg returns empty.
        let null_gs = srf(1067, "generate_series", vec![null_of(TypeId::INT4), int4(5)], TypeId::INT4);
        let mut op = func_scan(vec![item(null_gs)], false);
        assert!(drain(&mut op, ex).is_empty());
    });
}
