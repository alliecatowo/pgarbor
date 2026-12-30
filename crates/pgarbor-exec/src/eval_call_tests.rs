use std::cell::Cell;

use super::*;
use crate::context::{NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::array::Array;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::context::IoConfig;
use pgarbor_types::oids;

// Catalog OIDs (contracts/reference/pg18/pg_proc.csv, pg_operator.csv).
const INT4PL_OPER: u32 = 551;
const INT4PL_PROC: u32 = 177;
const INT4EQ_OPER: u32 = 96;
const INT4EQ_PROC: u32 = 65;
const INT4NE_OPER: u32 = 518;
const INT4NE_PROC: u32 = 144;
const INT4LT_PROC: u32 = 66;
const INT4GT_PROC: u32 = 147;
const INT4LE_PROC: u32 = 149;
const INT4GE_PROC: u32 = 150;

fn op(oper: u32, proc: u32, name: &str, strict: bool) -> OpRef {
    OpRef { op: oper, proc, name: name.to_string(), volatility: Volatility::Immutable, strict, collation: 0 }
}

fn dummy_expr() -> BoundExpr {
    BoundExpr { kind: ExprKind::Const(Datum::Null), ty: TypeId::INT4, collation: 0 }
}

fn int_array(vals: Vec<Datum>) -> Datum {
    Datum::Array(Box::new(Array::from_vec(oids::INT4, vals)))
}

/// Run `f` with an executor over an in-memory transaction and the bootstrapped catalog.
fn with_exec<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut txn = MemTxn::new();
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn row_cmp(kind: RowCompareKind, n: usize) -> RowCompare {
    let (lt_proc, name) = match kind {
        RowCompareKind::Lt => (INT4LT_PROC, "<"),
        RowCompareKind::Le => (INT4LE_PROC, "<="),
        RowCompareKind::Gt => (INT4GT_PROC, ">"),
        RowCompareKind::Ge => (INT4GE_PROC, ">="),
    };
    RowCompare {
        kind,
        left: (0..n).map(|_| dummy_expr()).collect(),
        right: (0..n).map(|_| dummy_expr()).collect(),
        ops: (0..n).map(|_| op(0, lt_proc, name, true)).collect(),
        eq_ops: (0..n).map(|_| op(0, INT4EQ_PROC, "=", true)).collect(),
    }
}

fn run_row_cmp(kind: RowCompareKind, l: Vec<Datum>, r: Vec<Datum>) -> Datum {
    let rc = row_cmp(kind, l.len());
    with_exec(|ex| row_compare_with(ex, &rc, |_, i| Ok((l[i].clone(), r[i].clone())))).expect("row compare")
}

#[test]
fn int4pl_through_operator_call() {
    let plus = op(INT4PL_OPER, INT4PL_PROC, "+", true);
    let v = with_exec(|ex| {
        call_operator(ex, &plus, &[Datum::Int4(1), Datum::Int4(2)], &[TypeId::INT4, TypeId::INT4], TypeId::INT4)
    })
    .expect("int4pl");
    assert_eq!(v, Datum::Int4(3));
}

#[test]
fn strict_operator_returns_null_for_null_argument() {
    let plus = op(INT4PL_OPER, INT4PL_PROC, "+", true);
    let v = with_exec(|ex| {
        call_operator(ex, &plus, &[Datum::Null, Datum::Int4(2)], &[TypeId::INT4, TypeId::INT4], TypeId::INT4)
    })
    .expect("null + 2");
    assert_eq!(v, Datum::Null);
}

#[test]
fn user_function_oid_is_unsupported() {
    let err = with_exec(|ex| resolve_handle(ex, 16384, "myfunc")).err().expect("user function must fail");
    assert!(err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
}

#[test]
fn any_is_three_valued() {
    let eq = op(INT4EQ_OPER, INT4EQ_PROC, "=", true);
    let arr = int_array(vec![Datum::Int4(1), Datum::Null, Datum::Int4(2)]);
    let ty = TypeId::INT4;
    let two = with_exec(|ex| any_all_values(ex, &eq, true, &Datum::Int4(2), ty, &arr, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("2 = any");
    assert_eq!(two, Datum::Bool(true));
    let three = with_exec(|ex| any_all_values(ex, &eq, true, &Datum::Int4(3), ty, &arr, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("3 = any");
    assert_eq!(three, Datum::Null);
    let empty = Datum::Array(Box::new(Array::empty(oids::INT4)));
    let none = with_exec(|ex| any_all_values(ex, &eq, true, &Datum::Int4(3), ty, &empty, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("3 = any('{}')");
    assert_eq!(none, Datum::Bool(false));
}

#[test]
fn all_with_not_equal() {
    let ne = op(INT4NE_OPER, INT4NE_PROC, "<>", true);
    let arr = int_array(vec![Datum::Int4(1), Datum::Int4(2)]);
    let v = with_exec(|ex| any_all_values(ex, &ne, false, &Datum::Int4(3), TypeId::INT4, &arr, TypeId::of(pgarbor_types::oids::INT4_ARRAY))).expect("3 <> all");
    assert_eq!(v, Datum::Bool(true));
}

#[test]
fn row_compare_lexicographic_with_nulls() {
    assert_eq!(run_row_cmp(RowCompareKind::Lt, vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(1), Datum::Int4(3)]), Datum::Bool(true));
    assert_eq!(run_row_cmp(RowCompareKind::Lt, vec![Datum::Int4(1), Datum::Null], vec![Datum::Int4(2), Datum::Int4(3)]), Datum::Bool(true));
    assert_eq!(run_row_cmp(RowCompareKind::Lt, vec![Datum::Int4(1), Datum::Null], vec![Datum::Int4(1), Datum::Int4(3)]), Datum::Null);
    assert_eq!(run_row_cmp(RowCompareKind::Le, vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(1), Datum::Int4(2)]), Datum::Bool(true));
    assert_eq!(run_row_cmp(RowCompareKind::Gt, vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(1), Datum::Int4(2)]), Datum::Bool(false));
}

#[test]
fn row_compare_decisive_first_column_uses_kind_operator() {
    // (5,0) > (1,0): the first column decides with the `>` operator of its type.
    let rc = row_cmp(RowCompareKind::Gt, 2);
    let v = with_exec(|ex| {
        row_compare_with(ex, &rc, |_, i| {
            Ok(if i == 0 { (Datum::Int4(5), Datum::Int4(1)) } else { (Datum::Int4(0), Datum::Int4(0)) })
        })
    })
    .expect("(5,0) > (1,0)");
    assert_eq!(v, Datum::Bool(true));
}

#[test]
fn op_expr_evaluates_constants() {
    let plus = op(INT4PL_OPER, INT4PL_PROC, "+", true);
    let c = |d: Datum| BoundExpr { kind: ExprKind::Const(d), ty: TypeId::INT4, collation: 0 };
    let o = OpExpr { op: plus, args: vec![c(Datum::Int4(1)), c(Datum::Int4(2))] };
    let v = with_exec(|ex| eval_op(ex, &o, TypeId::INT4, &[])).expect("1 + 2");
    assert_eq!(v, Datum::Int4(3));
    let n = OpExpr { op: op(INT4PL_OPER, INT4PL_PROC, "+", true), args: vec![c(Datum::Null), c(Datum::Int4(2))] };
    assert_eq!(with_exec(|ex| eval_op(ex, &n, TypeId::INT4, &[])).expect("NULL + 2"), Datum::Null);
}

#[test]
fn row_compare_expression_with_nulls() {
    let c = |d: Datum| BoundExpr { kind: ExprKind::Const(d), ty: TypeId::INT4, collation: 0 };
    let mut rc = row_cmp(RowCompareKind::Lt, 2);
    rc.left = vec![c(Datum::Int4(1)), c(Datum::Null)];
    rc.right = vec![c(Datum::Int4(2)), c(Datum::Int4(3))];
    assert_eq!(with_exec(|ex| eval_row_compare(ex, &rc, &[])).expect("(1,NULL) < (2,3)"), Datum::Bool(true));
}
