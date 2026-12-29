use super::*;
use std::cell::Cell;

use pgarbor_common::SqlState;
use pgarbor_plan::plan::OutCol;

use pgarbor_types::context::IoConfig;

use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::{Runtime, RowSource, SubPlanRt};

/// Test operator: yields `rows`, counts pulled rows and rescans.
struct RowsOp {
    rows: Vec<Row>,
    pos: usize,
    pulled: Rc<Cell<u32>>,
    rescans: Rc<Cell<u32>>,
    fail: bool,
}

impl RowsOp {
    fn boxed(rows: Vec<Row>, pulled: &Rc<Cell<u32>>, rescans: &Rc<Cell<u32>>) -> Box<dyn RowSource> {
        Box::new(RowsOp { rows, pos: 0, pulled: Rc::clone(pulled), rescans: Rc::clone(rescans), fail: false })
    }
}

impl RowSource for RowsOp {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        if self.fail {
            return Err(PgError::internal("boom"));
        }
        match self.rows.get(self.pos) {
            Some(r) => {
                self.pos += 1;
                self.pulled.set(self.pulled.get() + 1);
                Ok(Some(r.clone()))
            }
            None => Ok(None),
        }
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.pos = 0;
        self.rescans.set(self.rescans.get() + 1);
        Ok(())
    }
}

fn sub_rt(op: Box<dyn RowSource>, kind: SubLinkKind, initplan: bool, volatility: Volatility) -> SubPlanRt {
    SubPlanRt {
        id: 0,
        kind,
        n_params: 0,
        is_initplan: initplan,
        volatility,
        out: vec![OutCol { name: "c".to_string(), ty: TypeId::INT4 }],
        op: Some(op),
        cache: None,
    }
}

fn sub_ref(kind: SubLinkKind) -> SubPlanRef {
    SubPlanRef { plan_id: 0, kind, test: None, ops: Vec::new(), eq_ops: Vec::new(), args: Vec::new(), use_hash: false, unknown_eq_false: false }
}

/// Run `f` with a fresh executor over an in-memory transaction and the bootstrapped catalog.
fn with_exec<T>(f: impl FnOnce(&mut Executor) -> T) -> T {
    let mut txn = MemTxn::new();
    let cell = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn int(v: i32) -> Datum {
    Datum::Int4(v)
}

#[test]
fn exists_stops_after_first_row() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let rows = vec![vec![int(1)], vec![int(2)], vec![int(3)]];
    let op = RowsOp::boxed(rows, &pulled, &rescans);
    let r = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(op, SubLinkKind::Exists, false, Volatility::Volatile));
        eval_subplan(ex, &sub_ref(SubLinkKind::Exists), &[])
    });
    assert_eq!(r.ok(), Some(Datum::Bool(true)));
    assert_eq!(pulled.get(), 1);
    assert_eq!(rescans.get(), 1);
}

#[test]
fn exists_no_rows_is_false() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let op = RowsOp::boxed(Vec::new(), &pulled, &rescans);
    let r = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(op, SubLinkKind::Exists, false, Volatility::Volatile));
        eval_subplan(ex, &sub_ref(SubLinkKind::Exists), &[])
    });
    assert_eq!(r.ok(), Some(Datum::Bool(false)));
}

#[test]
fn scalar_two_rows_is_cardinality_error() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let op = RowsOp::boxed(vec![vec![int(1)], vec![int(2)]], &pulled, &rescans);
    let r = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(op, SubLinkKind::Scalar, false, Volatility::Volatile));
        eval_subplan(ex, &sub_ref(SubLinkKind::Scalar), &[])
    });
    assert!(matches!(&r, Err(e) if e.sqlstate == SqlState::CARDINALITY_VIOLATION));
}

#[test]
fn scalar_no_rows_is_null_and_one_row_is_value() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let empty = RowsOp::boxed(Vec::new(), &pulled, &rescans);
    let one = RowsOp::boxed(vec![vec![int(7)]], &pulled, &rescans);
    let (a, b) = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(empty, SubLinkKind::Scalar, false, Volatility::Volatile));
        ex.rt.subplans.push(sub_rt(one, SubLinkKind::Scalar, false, Volatility::Volatile));
        let mut s1 = sub_ref(SubLinkKind::Scalar);
        let a = eval_subplan(ex, &s1, &[]);
        s1.plan_id = 1;
        let b = eval_subplan(ex, &s1, &[]);
        (a, b)
    });
    assert_eq!(a.ok(), Some(Datum::Null));
    assert_eq!(b.ok(), Some(int(7)));
}

#[test]
fn initplan_runs_once_for_many_probes() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let op = RowsOp::boxed(vec![vec![int(5)]], &pulled, &rescans);
    let results = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(op, SubLinkKind::Scalar, true, Volatility::Stable));
        let sp = sub_ref(SubLinkKind::Scalar);
        let mut out = Vec::new();
        for _ in 0..3 {
            out.push(eval_subplan(ex, &sp, &[]));
        }
        out
    });
    assert_eq!(rescans.get(), 1);
    for r in results {
        assert_eq!(r.ok(), Some(int(5)));
    }
}

#[test]
fn volatile_uncorrelated_initplan_runs_once() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let op = RowsOp::boxed(vec![vec![int(5)]], &pulled, &rescans);
    with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(op, SubLinkKind::Scalar, true, Volatility::Volatile));
        let sp = sub_ref(SubLinkKind::Scalar);
        for _ in 0..3 {
            let _ = eval_subplan(ex, &sp, &[]);
        }
    });
    assert_eq!(rescans.get(), 1);
}

#[test]
fn error_pops_frame_and_restores_operator() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let op = Box::new(RowsOp { rows: Vec::new(), pos: 0, pulled, rescans, fail: true });
    let (r, frames, restored) = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(op, SubLinkKind::Exists, false, Volatility::Volatile));
        let r = eval_subplan(ex, &sub_ref(SubLinkKind::Exists), &[]);
        (r.is_err(), ex.rt.outer.len(), ex.rt.subplans[0].op.is_some())
    });
    assert!(r);
    assert_eq!(frames, 0);
    assert!(restored);
}

#[test]
fn array_keeps_nulls_and_empty_is_empty_array() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let op = RowsOp::boxed(vec![vec![int(1)], vec![Datum::Null]], &pulled, &rescans);
    let op2 = RowsOp::boxed(Vec::new(), &pulled, &rescans);
    let (a, b) = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(op, SubLinkKind::Array, false, Volatility::Volatile));
        ex.rt.subplans.push(sub_rt(op2, SubLinkKind::Array, false, Volatility::Volatile));
        let a = eval_subplan(ex, &sub_ref(SubLinkKind::Array), &[]);
        let mut s2 = sub_ref(SubLinkKind::Array);
        s2.plan_id = 1;
        let b = eval_subplan(ex, &s2, &[]);
        (a, b)
    });
    assert_eq!(a.ok(), Some(Datum::array(Array::from_vec(TypeId::INT4.oid, vec![int(1), Datum::Null]))));
    assert_eq!(b.ok(), Some(Datum::array(Array::empty(TypeId::INT4.oid))));
}

#[test]
fn row_subplan_returns_record_and_rejects_two_rows() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let mut rt_one = sub_rt(RowsOp::boxed(vec![vec![int(1), int(2)]], &pulled, &rescans), SubLinkKind::Row, false, Volatility::Volatile);
    rt_one.out = vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }];
    let op_two = RowsOp::boxed(vec![vec![int(1)], vec![int(2)]], &pulled, &rescans);
    let (a, b) = with_exec(|ex| {
        ex.rt.subplans.push(rt_one);
        ex.rt.subplans.push(sub_rt(op_two, SubLinkKind::Row, false, Volatility::Volatile));
        let a = eval_subplan(ex, &sub_ref(SubLinkKind::Row), &[]);
        let mut s2 = sub_ref(SubLinkKind::Row);
        s2.plan_id = 1;
        let b = eval_subplan(ex, &s2, &[]);
        (a, b)
    });
    assert_eq!(a.ok(), Some(Datum::record(vec![int(1), int(2)])));
    assert!(b.is_err());
}

#[test]
fn quantified_test_value_split_rules() {
    assert_eq!(split_test(int(3), 1).ok(), Some(vec![int(3)]));
    assert_eq!(split_test(Datum::Null, 2).ok(), Some(vec![Datum::Null, Datum::Null]));
    assert!(split_test(int(3), 2).is_err());
}

#[test]
fn quant_result_rules() {
    let none = QState::default();
    assert_eq!(quant_result(&none, false), Datum::Bool(false));
    assert_eq!(quant_result(&none, true), Datum::Bool(true));
    let nul = QState { any_row: true, saw_null: true, decided: None };
    assert_eq!(quant_result(&nul, false), Datum::Null);
    assert_eq!(quant_result(&nul, true), Datum::Null);
    let t = QState { any_row: true, saw_null: true, decided: Some(true) };
    assert_eq!(quant_result(&t, false), Datum::Bool(true));
}

/// `1 IN (select ...)` with rows {2, NULL} is NULL, {1, NULL} TRUE, no rows FALSE.
#[test]
fn in_subquery_three_valued() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let mk_sp = |plan_id: u32| SubPlanRef {
        plan_id,
        kind: SubLinkKind::Any,
        test: Some(Box::new(BoundExpr { kind: ExprKind::Const(int(1)), ty: TypeId::INT4, collation: 0 })),
        ops: vec![OpRef {
            op: 96,
            proc: 65,
            name: "=".to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        }],
        eq_ops: Vec::new(),
        args: Vec::new(),
        use_hash: false,
        unknown_eq_false: false,
    };
    let (a, b, c) = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(
            RowsOp::boxed(vec![vec![int(2)], vec![Datum::Null]], &pulled, &rescans),
            SubLinkKind::Any,
            false,
            Volatility::Volatile,
        ));
        ex.rt.subplans.push(sub_rt(
            RowsOp::boxed(vec![vec![int(1)], vec![Datum::Null]], &pulled, &rescans),
            SubLinkKind::Any,
            false,
            Volatility::Volatile,
        ));
        ex.rt.subplans.push(sub_rt(RowsOp::boxed(Vec::new(), &pulled, &rescans), SubLinkKind::Any, false, Volatility::Volatile));
        (eval_subplan(ex, &mk_sp(0), &[]), eval_subplan(ex, &mk_sp(1), &[]), eval_subplan(ex, &mk_sp(2), &[]))
    });
    assert_eq!(a.ok(), Some(Datum::Null));
    assert_eq!(b.ok(), Some(Datum::Bool(true)));
    assert_eq!(c.ok(), Some(Datum::Bool(false)));
}

/// `x > ALL (select ...)` over an empty sub-plan is TRUE.
#[test]
fn all_over_empty_is_true() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let sp = SubPlanRef {
        plan_id: 0,
        kind: SubLinkKind::All,
        test: Some(Box::new(BoundExpr { kind: ExprKind::Const(int(1)), ty: TypeId::INT4, collation: 0 })),
        ops: vec![OpRef {
            op: 521,
            proc: 147,
            name: ">".to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        }],
        eq_ops: Vec::new(),
        args: Vec::new(),
        use_hash: false,
        unknown_eq_false: false,
    };
    let r = with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(RowsOp::boxed(Vec::new(), &pulled, &rescans), SubLinkKind::All, false, Volatility::Volatile));
        eval_subplan(ex, &sp, &[])
    });
    assert_eq!(r.ok(), Some(Datum::Bool(true)));
}

/// An uncorrelated init-plan used by an ANY probe runs once for many probes.
#[test]
fn initplan_any_runs_once() {
    let pulled = Rc::new(Cell::new(0));
    let rescans = Rc::new(Cell::new(0));
    let sp = SubPlanRef {
        plan_id: 0,
        kind: SubLinkKind::Any,
        test: Some(Box::new(BoundExpr { kind: ExprKind::Const(int(2)), ty: TypeId::INT4, collation: 0 })),
        ops: vec![OpRef {
            op: 96,
            proc: 65,
            name: "=".to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        }],
        eq_ops: Vec::new(),
        args: Vec::new(),
        use_hash: false,
        unknown_eq_false: false,
    };
    with_exec(|ex| {
        ex.rt.subplans.push(sub_rt(
            RowsOp::boxed(vec![vec![int(1)], vec![int(2)]], &pulled, &rescans),
            SubLinkKind::Any,
            true,
            Volatility::Stable,
        ));
        for _ in 0..4 {
            let _ = eval_subplan(ex, &sp, &[]);
        }
    });
    assert_eq!(rescans.get(), 1);
}
