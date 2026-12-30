use super::common_key_type;
use crate::context::{PlanContext, PlannerState};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::optimizer::initsplan::{Entry, Problem, UniqueBy};
use crate::scan_cost::Cost;
use crate::index::Pick;
use crate::optimizer::pathnodes::{Path, PathNode, PlannerInfo, RelOptInfo, RelOptKind, ScanPath, Scanned, UniqueMethod};
use crate::optimizer::relids::{NullSets, Relids};
use crate::plan::{NodeKind, OutCol, PlanNode, SeqScan, TableRef};
use pgarbor_catalog::testing::{bootstrapped, with_tables};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, Datum, TypeId};
use std::rc::Rc;

fn col(rt: u32, attnum: i16) -> BoundExpr {
    BoundExpr::column(0, rt, attnum, TypeId::INT4)
}

fn int4_op(name: &str, oid: u32, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let op = OpRef { op: oid, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::INT4)
}

fn int4_eq(l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let op = OpRef { op: 96, proc: 0, name: "=".to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
}

#[test]
fn common_key_type_handles_builtin_widening_and_rejects_record() {
    let (_kv, env) = bootstrapped().expect("bootstrap");
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    assert_eq!(common_key_type(&st, TypeId::INT4, TypeId::INT8), Some(TypeId::INT8));
    assert_eq!(common_key_type(&st, TypeId::INT8, TypeId::INT8), Some(TypeId::INT8));
    assert_eq!(common_key_type(&st, TypeId::of(oids::RECORD), TypeId::of(oids::RECORD)), None);
    assert_eq!(common_key_type(&st, TypeId::INT8, TypeId::TEXT), None);
}

#[test]
fn create_unique_plan_keeps_group_key_and_projects_compound_ec_member() -> pgarbor_common::Result<()> {
    let (env, oids) = with_tables(&[("p2", &[("a", oids::INT4), ("b", oids::INT4)])])?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let lp = LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    let mut p = Problem {
        level: 0,
        entries: vec![None, Some(Entry {
            plan: lp.clone(),
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 4.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })],
        nulls: NullSets::new(),
        base: Relids::one(1),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: Default::default(),
        shares: None,
        view: None,
        limits: (8, 8),
    };
    let t1_b = col(1, 2);
    let compound = int4_op(
        "/",
        526,
        int4_op("+", 551, col(2, 1), col(2, 2)),
        BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
    );
    let clause = p.condition(&st, int4_eq(t1_b.clone(), compound.clone()), Relids::EMPTY);
    let leftover = p.equate(&st, clause, 0)?;
    assert!(leftover.is_none());
    let mut info = PlannerInfo::new(p, Rc::new(lp.clone()), &crate::paths::Goal::default());
    let rel = info.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(1), 4.0, 4.0));
    let path = Path {
        parent: rel,
        relids: Relids::one(1),
        required_outer: Relids::EMPTY,
        rows: 4.0,
        width: 8.0,
        cost: Cost { startup: 1.0, total: 2.0 },
        rescan: Cost { startup: 1.0, total: 2.0 },
        disabled_nodes: 0,
        pathkeys: Vec::new(),
        parallel_safe: true,
        parallel_aware: false,
        parallel_workers: 0,
        ppi_clauses: Vec::new(),
        node: PathNode::Scan(ScanPath { of: Scanned::Table(Rc::new(lp)), pick: Pick::Seq, names: Rc::new(Vec::new()), loops: None, searches: false }),
    };
    let table = TableRef {
        oid: oids[0],
        schema: "public".to_string(),
        name: "p2".to_string(),
        alias: "t1_5".to_string(),
        ncols: 2,
        col_types: vec![TypeId::INT4, TypeId::INT4],
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
    };
    let mut input = PlanNode::new(
        NodeKind::SeqScan(SeqScan { table, filter: None, with_rowid: false, system: Vec::new(), needed: vec![true, true], sample: None, tid: None }),
        vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }, OutCol { name: "b".to_string(), ty: TypeId::INT4 }],
    );
    input.vars = vec![col(1, 1), t1_b.clone()];
    let by = UniqueBy { exprs: vec![t1_b.clone()], ops: vec![96], sorts: true, hashes: true, same: vec![compound.clone()] };
    let node = info.create_unique_plan(&mut st, input, &by, UniqueMethod::Hash, &path)?;
    let NodeKind::Project(proj) = node.kind else {
        panic!("expected hidden Project over HashAggregate, got {:?}", node.kind);
    };
    assert_eq!(node.vars, vec![t1_b.clone(), compound]);
    assert_eq!(proj.exprs, vec![t1_b.clone(), t1_b.clone()]);
    let NodeKind::Aggregate(agg) = proj.input.kind else {
        panic!("expected HashAggregate under Project");
    };
    assert_eq!(agg.group_keys, vec![t1_b]);
    Ok(())
}

#[test]
fn sort_key_prefers_targetlist_and_computable_ec_member() -> pgarbor_common::Result<()> {
    let (_kv, env) = bootstrapped().expect("bootstrap");
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mk_problem = || Problem {
        level: 0,
        entries: vec![None, None, None],
        nulls: NullSets::new(),
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: Default::default(),
        shares: None,
        view: None,
        limits: (8, 8),
    };
    let t1_a = col(1, 1);
    let t1_b = col(1, 2);
    let t2_a = col(2, 1);
    let t2_b = col(2, 2);
    let coalesce = BoundExpr::new(ExprKind::Coalesce(vec![t2_a.clone(), t1_b.clone()]), TypeId::INT4);
    let coalesce_plus_zero = int4_op("+", 551, coalesce.clone(), BoundExpr::constant(Datum::Int4(0), TypeId::INT4));
    let relids = Relids::one(1).with(2);
    let above = Relids::one(3);

    // Case 1: `t1.a` and `t2.b` are only needed within `{1, 2}`, while `COALESCE(t2.a, t1.b)` is passed above `{1, 2}`.
    // `sort_key` must pick `(COALESCE(t2.a, t1.b) + 0)` (computable from targetlist), not `t1.a`.
    let mut st = PlannerState::new(&ctx);
    st.computed.insert(
        (0, 3),
        Rc::new(crate::placeholder::Computed {
            members: vec![1, 2],
            exprs: vec![(1, coalesce.clone())],
        }),
    );
    let lp_pair = LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2, 3],
        level: 0,
    };
    let mut p = mk_problem();
    let mut visible = Default::default();
    p.meet_computed(&st, &lp_pair, &Default::default(), &mut visible);
    p.note_needed(&BoundExpr::column(0, 3, 1, TypeId::INT4), above);
    p.note_needed(&t1_a, relids);
    p.note_needed(&t2_b, relids);
    let c1 = p.condition(&st, int4_eq(t1_a.clone(), t2_b.clone()), Relids::EMPTY);
    assert!(p.equate(&st, c1, 0)?.is_none());
    let c2 = p.condition(&st, int4_eq(t1_a.clone(), coalesce_plus_zero.clone()), Relids::EMPTY);
    assert!(p.equate(&st, c2, 0)?.is_none());
    let class = p.find_class(&t1_a, oids::INT4, &Rc::new(vec![1976]), 0).expect("equivalence class");
    let pk = super::PathKey { class, family: 1976, descending: false, nulls_first: false };
    let spec = p.sort_key(&st, &pk, relids)?;
    assert_eq!(spec.expr, coalesce_plus_zero);

    // Case 2: once `t1.a` itself is needed above `{1, 2}`, `t1.a` is in the targetlist and wins.
    p.note_needed(&t1_a, above);
    let spec = p.sort_key(&st, &pk, relids)?;
    assert_eq!(spec.expr, t1_a);
    Ok(())
}
