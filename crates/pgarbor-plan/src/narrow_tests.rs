use crate::plan::{JoinType, ProjectNode, TableRef};
use pgarbor_types::TypeId;

use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::plan::{CteScan, OutCol, ProjectSetNode, ValuesScan, WorkTableScan};
use pgarbor_catalog::testing;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::Datum;

fn with_state<T>(f: impl FnOnce(&mut PlannerState<'_>) -> Result<T>) -> Result<T> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    f(&mut st)
}

fn volatile_expr() -> BoundExpr {
    BoundExpr::new(
        ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
            func: 1598,
            name: "random".into(),
            args: Vec::new(),
            variadic: false,
            retset: false,
            volatility: Volatility::Volatile,
            strict: false,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation: 0,
            packed_arg: false,
            written_args: None,
        })),
        TypeId::FLOAT8,
    )
}

#[test]
fn values_scan_drops_unused_non_volatile_columns() -> Result<()> {
    with_state(|st| {
        let v1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let v2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let rows = vec![
            vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4), BoundExpr::constant(Datum::Int4(10), TypeId::INT4)],
            vec![BoundExpr::constant(Datum::Int4(2), TypeId::INT4), BoundExpr::constant(Datum::Int4(20), TypeId::INT4)],
        ];
        let mut input = PlanNode::new(
            NodeKind::ValuesScan(ValuesScan::new(rows, None)),
            vec![OutCol { name: "column1".into(), ty: TypeId::INT4 }, OutCol { name: "column2".into(), ty: TypeId::INT4 }],
        );
        input.vars = vec![v1.clone(), v2];
        let mut root = PlanNode::new(
            NodeKind::ProjectSet(Box::new(ProjectSetNode { input, exprs: vec![v1.clone()] })),
            vec![OutCol { name: "g".into(), ty: TypeId::INT4 }],
        );
        root.vars = vec![v1];
        cut_plan(st, &mut root)?;
        let NodeKind::ProjectSet(ps) = &root.kind else {
            return Err(PgError::internal("expected ProjectSet"));
        };
        let NodeKind::ValuesScan(vs) = &ps.input.kind else {
            return Err(PgError::internal("expected ValuesScan"));
        };
        assert_eq!(ps.input.out.len(), 1);
        assert_eq!(ps.input.out[0].name, "column1");
        assert_eq!(vs.rows.len(), 2);
        assert!(vs.rows.iter().all(|r| r.len() == 1));
        Ok(())
    })
}

#[test]
fn values_scan_keeps_filter_and_volatile_columns() -> Result<()> {
    with_state(|st| {
        let v1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let v2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let v3 = BoundExpr::column(0, 1, 3, TypeId::FLOAT8);
        let rows = vec![vec![
            BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
            BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
            volatile_expr(),
        ]];
        let mut node = PlanNode::new(
            NodeKind::ValuesScan(ValuesScan::new(rows, Some(v1.clone()))),
            vec![
                OutCol { name: "column1".into(), ty: TypeId::INT4 },
                OutCol { name: "column2".into(), ty: TypeId::INT4 },
                OutCol { name: "column3".into(), ty: TypeId::FLOAT8 },
            ],
        );
        node.vars = vec![v1, v2.clone(), v3];
        let mut cutter = Cutter { st, columns: HashMap::new() };
        let _ = cutter.cut(&mut node, &[1], Mode::Projects)?;
        let NodeKind::ValuesScan(vs) = &node.kind else {
            return Err(PgError::internal("expected ValuesScan"));
        };
        assert_eq!(node.out.len(), 3);
        assert_eq!(vs.rows[0].len(), 3);
        Ok(())
    })
}

#[test]
fn in_shown_order_orders_worktable_and_cte_scans_by_named_columns() -> Result<()> {
    with_state(|st| {
        // Query mentions column 4 (seq) before column 2 (t).
        st.named_columns.insert((0, 1), vec![4, 2]);
        let cutter = Cutter { st, columns: HashMap::new() };
        let col_t = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let col_seq = BoundExpr::column(0, 1, 4, TypeId::INT4);

        let mut wt = PlanNode::new(
            NodeKind::WorkTableScan(WorkTableScan { cte_id: 0, alias: "sg".into(), filter: None }),
            vec![OutCol { name: "t".into(), ty: TypeId::INT4 }, OutCol { name: "seq".into(), ty: TypeId::INT4 }],
        );
        wt.vars = vec![col_t.clone(), col_seq.clone()];
        let (need, slots) = cutter.in_shown_order(&wt, &[0, 1], vec![0, 1]);
        assert_eq!((need, slots), (vec![1, 0], vec![1, 0]));

        let mut cte = PlanNode::new(
            NodeKind::CteScan(CteScan { cte_id: 0, alias: "sg".into(), filter: None }),
            vec![OutCol { name: "t".into(), ty: TypeId::INT4 }, OutCol { name: "seq".into(), ty: TypeId::INT4 }],
        );
        cte.vars = vec![col_t, col_seq];
        let (need, slots) = cutter.in_shown_order(&cte, &[0, 1], vec![0, 1]);
        assert_eq!((need, slots), (vec![1, 0], vec![1, 0]));
        Ok(())
    })
}

#[test]
fn project_over_project_set_preserves_resjunk_sort_column_in_gather() -> Result<()> {
    with_state(|st| {
        use crate::plan::GatherNode;
        let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let mut scan = PlanNode::new(
            NodeKind::ValuesScan(ValuesScan::new(vec![vec![
                BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
            ]], None)),
            vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
        );
        scan.vars = vec![two.clone(), tenthous.clone()];
        let mut gather = PlanNode::new(
            NodeKind::Gather(Box::new(GatherNode {
                input: scan,
                workers: 4,
                single_copy: false,
                merge: vec![crate::plan::SortKeySpec { expr: tenthous.clone(), descending: false, nulls_first: false, collation: 0, using_op: None }],
                hidden: false,
                serial: Vec::new(),
                append_aware: false,
            })),
            vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
        );
        gather.vars = vec![two.clone(), tenthous.clone()];
        let mut ps = PlanNode::new(
            NodeKind::ProjectSet(Box::new(ProjectSetNode {
                input: gather,
                exprs: vec![two.clone(), tenthous.clone()],
            })),
            vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
        );
        ps.vars = vec![two.clone(), tenthous.clone()];
        let mut root = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode::new(ps, vec![BoundExpr::input_ref(0, TypeId::INT4)]))),
            vec![OutCol { name: "two".into(), ty: TypeId::INT4 }],
        );
        root.vars = vec![two];
        cut_plan(st, &mut root)?;
        let NodeKind::Project(top) = &root.kind else { return Err(PgError::internal("expected Project")) };
        let NodeKind::ProjectSet(ps) = &top.input.kind else { return Err(PgError::internal("expected ProjectSet")) };
        let NodeKind::Gather(g) = &ps.input.kind else { return Err(PgError::internal("expected Gather")) };
        assert_eq!(ps.exprs.len(), 2, "ProjectSet should keep resjunk tenthous");
        assert_eq!(top.input.out.len(), 2);
        assert_eq!(g.input.out.len(), 2);
        assert_eq!(ps.input.out.len(), 2, "Gather Merge should keep resjunk tenthous");
        Ok(())
    })
}

#[test]
fn dummy_update_result_width_uses_assignments_plus_ctid() -> Result<()> {
    use crate::plan::{ModifyOp, ModifyTableNode, ModifyTarget, ResultNode, UpdateSpec};
    use pgarbor_catalog::model::RelKind;

    with_state(|st| {
        let dummy = PlanNode::new(
            NodeKind::Result(ResultNode {
                exprs: vec![
                    BoundExpr::null(TypeId::INT4),
                    BoundExpr::null(TypeId::BPCHAR),
                    BoundExpr::null(TypeId::TID),
                ],
                one_time_filter: Some(BoundExpr::bool_const(false)),
                unscanned: Vec::new(),
            }),
            vec![
                OutCol { name: "a".into(), ty: TypeId::INT4 },
                OutCol { name: "b".into(), ty: TypeId::BPCHAR },
                OutCol { name: "ctid".into(), ty: TypeId::TID },
            ],
        );
        let meta = pgarbor_sql::ir::TargetTable {
            oid: 500,
            namespace: 2200,
            schema: "public".into(),
            name: "parted_tab".into(),
            kind: RelKind::PartitionedTable,
            columns: Vec::new(),
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        };
        let mut root = PlanNode::new(
            NodeKind::ModifyTable(Box::new(ModifyTableNode {
                op: ModifyOp::Update,
                target: ModifyTarget {
                    table: TableRef {
                        oid: 500,
                        schema: "public".into(),
                        name: "parted_tab".into(),
                        alias: "parted_tab".into(),
                        ncols: 2,
                        col_types: vec![TypeId::INT4, TypeId::BPCHAR],
                        select_cols: Vec::new(),
                        select_acl: None,
                        check_as: None,
                    },
                    rt: 1,
                    members: Vec::new(),
                    meta,
                    checks: Vec::new(),
                    wco: Vec::new(),
                },
                input: dummy,
                rowid_slot: Some(2),
                insert: None,
                update: Some(UpdateSpec {
                    assignments: vec![(1, BoundExpr::constant(Datum::Int4(2), TypeId::INT4))],
                    generated: Vec::new(),
                    carried: Vec::new(),
                }),
                returning: Vec::new(),
                returning_extra_from: None,
                target_system: Vec::new(),
                returning_system: Vec::new(),
                returning_versions: false,
                returning_routed_system: false,
                returning_routed_old_system: false,
                merge: None,
            })),
            Vec::new(),
        );
        cut_plan(st, &mut root)?;
        let NodeKind::ModifyTable(mt) = &root.kind else { return Err(PgError::internal("expected ModifyTable")) };
        assert_eq!(mt.input.est.width, 10, "dummy UPDATE Result width should be 4 (int4) + 6 (ctid) = 10");
        Ok(())
    })
}

#[test]
fn materialize_over_filtered_subquery_scan_keeps_filter_column() -> Result<()> {
    use crate::plan::{FilterNode, MaterializeNode, SubqueryScan};
    with_state(|st| {
        let f1 = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let g = BoundExpr::column(0, 2, 2, TypeId::INT4);
        let mut inner = PlanNode::new(
            NodeKind::ValuesScan(ValuesScan::new(
                vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4), BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]],
                None,
            )),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
        );
        inner.vars = vec![f1.clone(), g.clone()];
        let mut scan = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode {
                input: inner,
                exprs: vec![f1.clone(), g.clone()],
                scan: Some(Box::new(SubqueryScan { level: 0, rt_index: 2, width: 2, merged: false, whole: false, copied: false })),
                shown: None,
                keep_input: false,
            })),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
        );
        scan.vars = vec![f1.clone(), g.clone()];
        let eq = OpRef_eq();
        let pred = BoundExpr::new(
            ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr { op: eq, args: vec![f1.clone(), g.clone()] })),
            TypeId::BOOL,
        );
        let mut filt = PlanNode::new(
            NodeKind::Filter(Box::new(FilterNode { input: scan, predicate: pred, gate: false })),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
        );
        filt.vars = vec![f1.clone(), g];
        let mut mat = PlanNode::new(
            NodeKind::Materialize(Box::new(MaterializeNode { input: filt })),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
        );
        mat.vars = vec![f1, BoundExpr::column(0, 2, 2, TypeId::INT4)];
        let mut cutter = Cutter { st, columns: HashMap::new() };
        let cut = cutter.cut(&mut mat, &[0], Mode::Loose)?;
        assert_eq!(cut.widths.len(), 2, "Materialize over Filter -> SubqueryScan should keep f1 and g");
        assert_eq!(mat.out.len(), 2);
        Ok(())
    })
}

#[allow(non_snake_case)]
fn OpRef_eq() -> pgarbor_sql::ir::OpRef {
    pgarbor_sql::ir::OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 }
}

#[test]
fn cut_join_preserves_need_order_before_join_cond_columns() -> Result<()> {
    use crate::plan::HashJoinNode;
    with_state(|st| {
        let t2_q1 = BoundExpr::column(0, 2, 1, TypeId::INT8);
        let t2_q2 = BoundExpr::column(0, 2, 2, TypeId::INT8);
        let t3_q1 = BoundExpr::column(0, 3, 1, TypeId::INT8);
        let t1_q1 = BoundExpr::column(0, 1, 1, TypeId::INT8);
        let make_scan = |cols: Vec<(BoundExpr, &str)>| {
            let vars: Vec<BoundExpr> = cols.iter().map(|(e, _)| e.clone()).collect();
            let out: Vec<OutCol> = cols.into_iter().map(|(_, n)| OutCol { name: n.into(), ty: TypeId::INT8 }).collect();
            let mut n = PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), out);
            n.vars = vars;
            n
        };
        let eq = OpRef_eq();
        let hj_inner = PlanNode::new(
            NodeKind::HashJoin(Box::new(HashJoinNode {
                inner_unique: false,
                join_type: JoinType::Inner,
                outer: make_scan(vec![(t2_q1.clone(), "q1"), (t2_q2.clone(), "q2")]),
                inner: make_scan(vec![(t3_q1.clone(), "q1")]),
                outer_keys: vec![t2_q2.clone()],
                inner_keys: vec![t3_q1.clone()],
                eq_ops: vec![eq.clone()],
                qual: None,
                parallel: false,
            })),
            vec![
                OutCol { name: "q1".into(), ty: TypeId::INT8 },
                OutCol { name: "q2".into(), ty: TypeId::INT8 },
                OutCol { name: "q1".into(), ty: TypeId::INT8 },
            ],
        );
        let mut hj_inner = hj_inner;
        hj_inner.vars = vec![t2_q1.clone(), t2_q2.clone(), t3_q1];
        let mut hj_outer = PlanNode::new(
            NodeKind::HashJoin(Box::new(HashJoinNode {
                inner_unique: false,
                join_type: JoinType::Right,
                outer: hj_inner,
                inner: make_scan(vec![(t1_q1.clone(), "q1")]),
                outer_keys: vec![t2_q1.clone()],
                inner_keys: vec![t1_q1.clone()],
                eq_ops: vec![eq],
                qual: None,
                parallel: false,
            })),
            vec![
                OutCol { name: "q1".into(), ty: TypeId::INT8 },
                OutCol { name: "q2".into(), ty: TypeId::INT8 },
                OutCol { name: "q1".into(), ty: TypeId::INT8 },
                OutCol { name: "q1".into(), ty: TypeId::INT8 },
            ],
        );
        hj_outer.vars = vec![t2_q1.clone(), t2_q2.clone(), BoundExpr::column(0, 3, 1, TypeId::INT8), t1_q1.clone()];
        let mut cutter = Cutter { st, columns: HashMap::new() };
        // Ask for `[t1.q1, t2.q2]`, matching `subselect:2478`: outer HashJoin must emit `[t2.q2, t2.q1]`.
        let _ = cutter.cut(&mut hj_outer, &[3, 1], Mode::Small)?;
        let outer_node = match &hj_outer.kind {
            NodeKind::Project(p) => &p.input,
            _ => &hj_outer,
        };
        let NodeKind::HashJoin(outer_hj) = &outer_node.kind else {
            return Err(PgError::internal("expected outer HashJoin"));
        };
        let NodeKind::Project(proj) = &outer_hj.outer.kind else {
            return Err(PgError::internal("expected Project over inner HashJoin"));
        };
        assert_eq!(proj.input.vars.len(), 3);
        assert_eq!(outer_hj.outer.vars, vec![t2_q2, t2_q1]);
        Ok(())
    })
}

#[test]
fn project_set_reorders_split_inner_srfs_first() -> Result<()> {
    with_state(|st| {
        let f1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let srf = BoundExpr::new(
            ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
                func: 1067,
                name: "generate_series".into(),
                args: vec![
                    BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                    BoundExpr::constant(Datum::Int4(50), TypeId::INT4),
                ],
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
                packed_arg: false,
                written_args: None,
            })),
            TypeId::INT4,
        );
        let mut input = PlanNode::new(
            NodeKind::ValuesScan(ValuesScan::new(vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]], None)),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }],
        );
        input.vars = vec![f1.clone()];
        let mut ps = PlanNode::new(
            NodeKind::ProjectSet(Box::new(ProjectSetNode {
                input,
                exprs: vec![BoundExpr::input_ref(0, TypeId::INT4), srf.clone()],
            })),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "?column?".into(), ty: TypeId::INT4 }],
        );
        ps.vars = vec![f1.clone(), srf.clone()];
        let mut top = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode::new(
                ps,
                vec![BoundExpr::input_ref(0, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)],
            ))),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
        );
        top.vars = vec![f1.clone(), srf.clone()];
        cut_plan(st, &mut top)?;
        let NodeKind::Project(p) = &top.kind else { return Err(PgError::internal("expected Project")) };
        let NodeKind::ProjectSet(ps) = &p.input.kind else { return Err(PgError::internal("expected ProjectSet")) };
        assert_eq!(p.input.vars, vec![srf, f1]);
        assert_eq!(p.exprs, vec![BoundExpr::input_ref(1, TypeId::INT4), BoundExpr::input_ref(0, TypeId::INT4)]);
        assert_eq!(ps.exprs.len(), 2);
        Ok(())
    })
}

#[test]
fn cut_join_places_computed_phvs_after_plain_vars() -> Result<()> {
    use crate::plan::HashJoinNode;
    use std::rc::Rc;

    with_state(|st| {
        let t2_q1 = BoundExpr::column(0, 2, 1, TypeId::INT8);
        let t2_q2 = BoundExpr::column(0, 2, 2, TypeId::INT8);
        let phv = BoundExpr::column(0, 4, 1, TypeId::INT8);
        let t1_q2 = BoundExpr::column(0, 1, 2, TypeId::INT8);
        st.computed.insert(
            (0, 4),
            Rc::new(crate::placeholder::Computed { exprs: vec![(1, t2_q1.clone())], members: vec![3] }),
        );
        let make_scan = |cols: Vec<(BoundExpr, &str)>| {
            let vars: Vec<BoundExpr> = cols.iter().map(|(e, _)| e.clone()).collect();
            let out: Vec<OutCol> = cols.into_iter().map(|(_, n)| OutCol { name: n.into(), ty: TypeId::INT8 }).collect();
            let mut n = PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), out);
            n.vars = vars;
            n
        };
        let eq = OpRef_eq();
        let mut inner_j = PlanNode::new(
            NodeKind::HashJoin(Box::new(HashJoinNode {
                inner_unique: false,
                join_type: JoinType::Left,
                outer: make_scan(vec![(t2_q1.clone(), "q1"), (t2_q2.clone(), "q2")]),
                inner: make_scan(vec![(phv.clone(), "x")]),
                outer_keys: vec![t2_q1],
                inner_keys: vec![BoundExpr::column(0, 3, 2, TypeId::INT8)],
                eq_ops: vec![eq.clone()],
                qual: None,
                parallel: false,
            })),
            vec![
                OutCol { name: "q1".into(), ty: TypeId::INT8 },
                OutCol { name: "q2".into(), ty: TypeId::INT8 },
                OutCol { name: "x".into(), ty: TypeId::INT8 },
            ],
        );
        inner_j.vars = vec![BoundExpr::column(0, 2, 1, TypeId::INT8), t2_q2.clone(), phv.clone()];
        let mut outer_j = PlanNode::new(
            NodeKind::HashJoin(Box::new(HashJoinNode {
                inner_unique: false,
                join_type: JoinType::Right,
                outer: inner_j,
                inner: make_scan(vec![(t1_q2.clone(), "q2")]),
                outer_keys: vec![t2_q2.clone()],
                inner_keys: vec![t1_q2.clone()],
                eq_ops: vec![eq],
                qual: None,
                parallel: false,
            })),
            vec![
                OutCol { name: "q1".into(), ty: TypeId::INT8 },
                OutCol { name: "q2".into(), ty: TypeId::INT8 },
                OutCol { name: "x".into(), ty: TypeId::INT8 },
                OutCol { name: "q2".into(), ty: TypeId::INT8 },
            ],
        );
        outer_j.vars = vec![BoundExpr::column(0, 2, 1, TypeId::INT8), t2_q2.clone(), phv.clone(), t1_q2];
        let mut cutter = Cutter { st, columns: HashMap::new() };
        let _ = cutter.cut(&mut outer_j, &[3, 2], Mode::Small)?;
        let outer_node = match &outer_j.kind {
            NodeKind::Project(p) => &p.input,
            _ => &outer_j,
        };
        let NodeKind::HashJoin(ohj) = &outer_node.kind else {
            return Err(PgError::internal("expected outer HashJoin"));
        };
        assert_eq!(ohj.outer.vars, vec![t2_q2, phv], "plain Var must precede Computed PHV");
        Ok(())
    })
}
