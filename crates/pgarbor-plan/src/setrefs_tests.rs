use super::*;
use crate::plan::{AggCall, AggSplit, AggStrategy, FilterNode, FrameSpec, JoinType, NestedLoopNode, PlanKind, SeqScan, SubPlanDef, WindowAggNode, WindowCall};
use pgarbor_catalog::invalidation::PlanDeps;
use pgarbor_catalog::persist::CatalogVersion;
use pgarbor_sql::ir::{Aggref, FrameExclusion, FrameUnits, OuterRef, SubLinkKind, SubPlanRef, WindowFunc};
use pgarbor_types::catalog_data::{AggKind, Volatility};

pub(super) fn col(rt: u32, attnum: i16) -> BoundExpr {
    BoundExpr::column(0, rt, attnum, TypeId::INT4)
}

pub(super) fn outs(n: usize) -> Vec<OutCol> {
    (0..n).map(|i| OutCol { name: format!("c{}", i + 1), ty: TypeId::INT4 }).collect()
}

/// Scan of range-table entry `rt` with `ncols` int4 columns (a self join reuses the same OID).
pub(super) fn scan(rt: u32, ncols: u32) -> PlanNode {
    let table = TableRef {
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
        oid: 16384,
        schema: "public".to_string(),
        name: "t".to_string(),
        alias: format!("t{rt}"),
        ncols,
        col_types: vec![TypeId::INT4; ncols as usize],
    };
    let mut node = PlanNode::new(
        NodeKind::SeqScan(SeqScan { table, filter: None, with_rowid: false, system: Vec::new(), needed: vec![true; ncols as usize], sample: None, tid: None }),
        outs(ncols as usize),
    );
    node.vars = (1..=ncols).map(|i| col(rt, i as i16)).collect();
    node
}

pub(super) fn project(input: PlanNode, exprs: Vec<BoundExpr>, out: Vec<OutCol>) -> PlanNode {
    PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(input, exprs))), out)
}

pub(super) fn plan_of(root: PlanNode) -> Plan {
    Plan {
        kind: PlanKind::Select,
        root,
        subplans: Vec::new(),
        ctes: Vec::new(),
        output: Vec::new(),
        param_types: Vec::new(),
        view_access: Vec::new(),
        depends_on_role: false,
        deps: PlanDeps::default(),
        unscanned: Vec::new(),
        partitioned: Vec::new(),
        catalog_version: CatalogVersion::default(),
    }
}

pub(super) fn count_expr(arg: BoundExpr) -> BoundExpr {
    BoundExpr::new(
        ExprKind::Aggref(Box::new(Aggref {
            agg: 2147,
            name: "count".to_string(),
            args: vec![arg],
            direct_args: Vec::new(),
            kind: AggKind::Normal,
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            variadic: false,
            levels_up: 0,
        })),
        TypeId::INT8,
    )
}

#[test]
fn scan_filter_uses_own_vars() {
    let mut s = scan(1, 2);
    if let NodeKind::SeqScan(ss) = &mut s.kind {
        ss.filter = Some(BoundExpr::not(col(1, 2)));
    }
    let mut plan = plan_of(s);
    finalize(&mut plan).expect("finalize");
    match &plan.root.kind {
        NodeKind::SeqScan(ss) => {
            let f = ss.filter.as_ref().expect("filter kept");
            match &f.kind {
                ExprKind::Bool(b) => assert_eq!(b.args[0].kind, ExprKind::InputRef(1)),
                other => panic!("unexpected filter {other:?}"),
            }
        }
        other => panic!("root is not a scan: {other:?}"),
    }
    assert!(verify_executable(&plan).is_ok());
}

#[test]
fn identity_project_over_scan_is_removed() {
    let p = project(scan(1, 2), vec![col(1, 1), col(1, 2)], outs(2));
    let mut plan = plan_of(p);
    finalize(&mut plan).expect("finalize");
    assert!(matches!(plan.root.kind, NodeKind::SeqScan(_)));
    assert_eq!(plan.root.out.len(), 2);
}

#[test]
fn self_join_qual_and_project_slots() {
    let outer = scan(1, 2);
    let inner = scan(2, 2);
    let mut join_vars = outer.vars.clone();
    join_vars.extend(inner.vars.clone());
    let qual = BoundExpr::and_all(vec![col(1, 1), col(2, 1)]);
    let mut j = PlanNode::new(
        NodeKind::NestedLoop(Box::new(NestedLoopNode {
            inner_unique: false,
            join_type: JoinType::Inner,
            outer,
            inner,
            qual: Some(qual),
            inner_params: Vec::new(),
        })),
        outs(4),
    );
    j.vars = join_vars;
    let root = project(j, vec![col(2, 2), col(1, 2)], outs(2));
    let mut plan = plan_of(root);
    finalize(&mut plan).expect("finalize");
    let NodeKind::Project(p) = &plan.root.kind else {
        panic!("root is not a project");
    };
    assert_eq!(p.exprs[0].kind, ExprKind::InputRef(3));
    assert_eq!(p.exprs[1].kind, ExprKind::InputRef(1));
    let NodeKind::NestedLoop(nl) = &p.input.kind else {
        panic!("input is not a nested loop");
    };
    let q = nl.qual.as_ref().expect("qual kept");
    match &q.kind {
        ExprKind::Bool(b) => {
            assert_eq!(b.args[0].kind, ExprKind::InputRef(0));
            assert_eq!(b.args[1].kind, ExprKind::InputRef(2));
        }
        other => panic!("unexpected qual {other:?}"),
    }
}

#[test]
fn aggregate_having_aggref_and_grouping_mask() {
    let agg_expr = count_expr(col(1, 2));
    let mut agg = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            split: Default::default(),
            strategy: AggStrategy::Hashed,
            input: scan(1, 2),
            group_keys: vec![col(1, 1)],
            aggs: vec![AggCall {
                agg: 2147,
                name: "count".to_string(),
                args: vec![col(1, 2)],
                direct_args: Vec::new(),
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                result_type: TypeId::INT8,
                arg_types: vec![TypeId::INT4],
            }],
            grouping_sets: Some(vec![vec![0]]),
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            expected_groups: vec![1.0],
            having: Some(agg_expr.clone()),
        })),
        outs(3),
    );
    agg.vars = vec![col(1, 1), agg_expr.clone()];
    let grouping = BoundExpr::new(
        ExprKind::Grouping(Box::new(GroupingExpr { args: vec![0], exprs: Vec::new(), mask_slot: None, levels_up: 0 })),
        TypeId::INT4,
    );
    let root = project(agg, vec![agg_expr.clone(), grouping], outs(2));
    let mut plan = plan_of(root);
    finalize(&mut plan).expect("finalize");
    let NodeKind::Project(p) = &plan.root.kind else {
        panic!("root is not a project");
    };
    assert_eq!(p.exprs[0].kind, ExprKind::InputRef(1));
    assert_eq!(
        p.exprs[1].kind,
        ExprKind::Grouping(Box::new(GroupingExpr { args: vec![0], exprs: Vec::new(), mask_slot: Some(2), levels_up: 0 }))
    );
    let NodeKind::Aggregate(a) = &p.input.kind else {
        panic!("input is not an aggregate");
    };
    assert_eq!(a.group_keys[0].kind, ExprKind::InputRef(0));
    assert_eq!(a.aggs[0].args[0].kind, ExprKind::InputRef(1));
    assert_eq!(a.having.as_ref().map(|h| h.kind.clone()), Some(ExprKind::InputRef(1)));
}

#[test]
fn pass_through_project_over_filtered_scan_disappears() {
    let mut s = scan(1, 2);
    if let NodeKind::SeqScan(ss) = &mut s.kind {
        ss.filter = Some(BoundExpr::not(col(1, 2)));
    }
    let mut inner = project(s, vec![col(1, 1), col(1, 2)], outs(2));
    inner.vars = vec![BoundExpr::column(0, 2, 1, TypeId::INT4), BoundExpr::column(0, 2, 2, TypeId::INT4)];
    let root = project(inner, vec![BoundExpr::column(0, 2, 2, TypeId::INT4)], outs(1));
    let mut plan = plan_of(root);
    finalize(&mut plan).expect("finalize");
    let NodeKind::Project(p) = &plan.root.kind else {
        panic!("root is not a project");
    };
    assert_eq!(p.exprs[0].kind, ExprKind::InputRef(1));
    assert!(matches!(p.input.kind, NodeKind::SeqScan(_)));
}

#[test]
fn window_function_in_parent_project_maps_past_input_width() {
    let wf = BoundExpr::new(
        ExprKind::WindowFunc(Box::new(WindowFunc {
            func: 3100,
            name: "row_number".to_string(),
            args: Vec::new(),
            is_agg: false,
            star: false,
            distinct: false,
            variadic: false,
            filter: None,
            ignore_nulls: false,
            window: 0,
        })),
        TypeId::INT8,
    );
    let mut w = PlanNode::new(
        NodeKind::WindowAgg(Box::new(WindowAggNode {
            input: scan(1, 2),
            partition_by: Vec::new(),
            order_by: Vec::new(),
            frame: FrameSpec {
                units: FrameUnits::Rows,
                start: FrameBound::UnboundedPreceding,
                end: FrameBound::CurrentRow,
                exclusion: FrameExclusion::NoOthers,
                is_default: false,
                between: false,
            },
            window_name: "w".to_string(),
            run_condition: None,
            filter: None,
            top: true,
            funcs: vec![WindowCall {
                func: 3100,
                name: "row_number".to_string(),
                args: Vec::new(),
                is_agg: false,
                star: false,
                filter: None,
                ignore_nulls: false,
                result_type: TypeId::INT8,
                arg_types: Vec::new(),
            }],
        })),
        outs(3),
    );
    w.vars = vec![col(1, 1), col(1, 2), wf.clone()];
    let root = project(w, vec![wf], outs(1));
    let mut plan = plan_of(root);
    finalize(&mut plan).expect("finalize");
    let NodeKind::Project(p) = &plan.root.kind else {
        panic!("root is not a project");
    };
    assert_eq!(p.exprs[0].kind, ExprKind::InputRef(2));
}

#[test]
fn correlated_subplan_args_are_translated() {
    let mut sub_scan = scan(5, 1);
    if let NodeKind::SeqScan(ss) = &mut sub_scan.kind {
        ss.filter = Some(BoundExpr::not(BoundExpr::new(
            ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }),
            TypeId::INT4,
        )));
    }
    let predicate = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Exists,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: vec![col(1, 1)],
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    let filter = PlanNode::new(
        NodeKind::Filter(Box::new(FilterNode { input: scan(1, 2), predicate, gate: false })),
        outs(2),
    );
    let mut plan = plan_of(filter);
    plan.subplans.push(SubPlanDef {
        id: 0,
        plan_num: 0,
        kind: SubLinkKind::Exists,
        plan: sub_scan,
        n_params: 1,
        is_initplan: false,
        volatility: Volatility::Volatile,
    });
    finalize(&mut plan).expect("finalize");
    let NodeKind::Filter(f) = &plan.root.kind else {
        panic!("root is not a filter");
    };
    match &f.predicate.kind {
        ExprKind::SubPlan(sp) => assert_eq!(sp.args[0].kind, ExprKind::InputRef(0)),
        other => panic!("unexpected predicate {other:?}"),
    }
    let NodeKind::SeqScan(ss) = &plan.subplans[0].plan.kind else {
        panic!("sub-plan root is not a scan");
    };
    match ss.filter.as_ref().map(|e| &e.kind) {
        Some(ExprKind::Bool(b)) => {
            assert_eq!(b.args[0].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }))
        }
        other => panic!("unexpected sub-plan filter {other:?}"),
    }
    assert!(verify_executable(&plan).is_ok());
}

#[test]
fn unmatched_column_is_internal_error() {
    let p = project(scan(1, 2), vec![BoundExpr::column(0, 9, 1, TypeId::INT4)], outs(1));
    let mut plan = plan_of(p);
    let err = finalize(&mut plan).expect_err("unmatched column must fail");
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(err.message, "variable not found in subplan target list");
}

#[test]
fn verify_rejects_leftover_column() {
    let plan = plan_of(project(scan(1, 2), vec![col(1, 1)], outs(1)));
    assert!(verify_executable(&plan).is_err());
}

#[test]
fn native_gather_merge_rewrites_merge_keys() {
    let s = scan(1, 2);
    let vars = s.vars.clone();
    let out = s.out.clone();
    let merge = vec![crate::plan::SortKeySpec {
        expr: col(1, 2),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    }];
    let mut g = PlanNode::new(
        NodeKind::Gather(Box::new(crate::plan::GatherNode {
            input: s,
            workers: 2,
            single_copy: false,
            merge,
            hidden: false,
            serial: Vec::new(),
            append_aware: false,
        })),
        out,
    );
    g.vars = vars;
    let mut plan = plan_of(g);
    finalize(&mut plan).expect("finalize");
    let NodeKind::Gather(gn) = &plan.root.kind else {
        panic!("root is not a gather");
    };
    assert_eq!(gn.merge[0].expr.kind, ExprKind::InputRef(1));
    assert!(verify_executable(&plan).is_ok());
}

#[test]
fn native_final_over_gather_merge_partial_aligns_merge_keys() {
    let s = scan(1, 2);
    let agg_expr = count_expr(col(1, 2));
    let mut partial = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            split: AggSplit::Partial,
            strategy: AggStrategy::Sorted,
            input: s,
            group_keys: vec![col(1, 2)],
            aggs: vec![AggCall {
                agg: 2147,
                name: "count".to_string(),
                args: vec![col(1, 2)],
                direct_args: Vec::new(),
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                result_type: TypeId::INT8,
                arg_types: vec![TypeId::INT4],
            }],
            grouping_sets: None,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            expected_groups: vec![1.0],
            having: None,
        })),
        outs(2),
    );
    partial.vars = vec![col(1, 2), agg_expr.clone()];
    let mut gathered = PlanNode::new(
        NodeKind::Gather(Box::new(crate::plan::GatherNode {
            input: partial,
            workers: 2,
            single_copy: false,
            merge: vec![crate::plan::SortKeySpec {
                expr: col(1, 2),
                descending: false,
                nulls_first: false,
                collation: 0,
                using_op: None,
            }],
            hidden: false,
            serial: Vec::new(),
            append_aware: false,
        })),
        outs(2),
    );
    gathered.vars = vec![col(1, 2), agg_expr.clone()];
    let mut final_agg = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            split: AggSplit::Final,
            strategy: AggStrategy::Hashed,
            input: gathered,
            group_keys: vec![col(1, 2)],
            aggs: Vec::new(),
            grouping_sets: None,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            expected_groups: vec![1.0],
            having: Some(agg_expr.clone()),
        })),
        outs(2),
    );
    final_agg.vars = vec![col(1, 2), agg_expr];
    let mut plan = plan_of(final_agg);
    finalize(&mut plan).expect("finalize");
    let NodeKind::Aggregate(fa) = &plan.root.kind else {
        panic!("root is not final aggregate");
    };
    assert_eq!(fa.split, AggSplit::Final);
    assert_eq!(fa.group_keys[0].kind, ExprKind::InputRef(1));
    assert_eq!(fa.having.as_ref().map(|h| h.kind.clone()), Some(ExprKind::InputRef(1)));
    let NodeKind::Gather(gn) = &fa.input.kind else {
        panic!("final input is not gather");
    };
    assert_eq!(gn.merge[0].expr.kind, ExprKind::InputRef(1));
    assert!(verify_executable(&plan).is_ok());
}
