use super::tests::{col, count_expr, outs, plan_of, project, scan};
use super::*;
use crate::plan::{AggCall, AggSplit, AggStrategy};
use pgarbor_sql::ir::Aggref;

#[test]
fn final_agg_over_sort_append_and_sort_gather_resolves_vars() {
    let agg_expr = BoundExpr::new(
        ExprKind::Aggref(Box::new(Aggref {
            agg: 2147,
            name: "count".to_string(),
            args: Vec::new(),
            direct_args: Vec::new(),
            kind: pgarbor_types::catalog_data::AggKind::Normal,
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: true,
            variadic: false,
            levels_up: 0,
        })),
        TypeId::INT8,
    );
    let make_partial = || {
        let mut s = scan(1, 2);
        let mut partial = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Partial,
                strategy: AggStrategy::Hashed,
                input: std::mem::replace(&mut s, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new())),
                group_keys: vec![col(1, 2)],
                aggs: vec![AggCall {
                    agg: 2147,
                    name: "count".to_string(),
                    args: Vec::new(),
                    direct_args: Vec::new(),
                    distinct: false,
                    filter: None,
                    order_by: Vec::new(),
                    star: true,
                    result_type: TypeId::INT8,
                    arg_types: Vec::new(),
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
        partial
    };
    let sort_key = crate::plan::SortKeySpec {
        expr: col(1, 2),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    };

    // Case 1: Finalize GroupAggregate -> Sort -> Append -> Partial HashAggregate
    let mut append = PlanNode::new(
        NodeKind::Append(AppendNode { children: vec![make_partial(), make_partial()], ..AppendNode::default() }),
        outs(2),
    );
    append.vars = vec![col(1, 2), agg_expr.clone()];
    let mut sorted = PlanNode::new(
        NodeKind::Sort(Box::new(crate::plan::SortNode {
            input: append,
            keys: vec![sort_key.clone()],
            limit: None,
            presorted: 0,
        })),
        outs(2),
    );
    sorted.vars = vec![col(1, 2), agg_expr.clone()];
    let mut final_agg = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            split: AggSplit::Final,
            strategy: AggStrategy::Sorted,
            input: sorted,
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
    final_agg.vars = vec![col(1, 2), agg_expr.clone()];
    let mut plan = plan_of(final_agg);
    finalize(&mut plan).expect("finalize sort->append");
    let NodeKind::Aggregate(fa) = &plan.root.kind else {
        panic!("root is not final aggregate");
    };
    assert_eq!(fa.group_keys[0].kind, ExprKind::InputRef(1));
    assert_eq!(fa.aggs.len(), 1);
    assert_eq!(fa.having.as_ref().map(|h| h.kind.clone()), Some(ExprKind::InputRef(1)));
    let NodeKind::Sort(sn) = &fa.input.kind else {
        panic!("final input is not sort");
    };
    assert_eq!(sn.keys[0].expr.kind, ExprKind::InputRef(0));
    assert!(matches!(sn.input.kind, NodeKind::Append(_)));
    assert!(verify_executable(&plan).is_ok());

    // Case 2: Finalize GroupAggregate -> Sort -> Gather -> Partial HashAggregate
    let mut gathered = PlanNode::new(
        NodeKind::Gather(Box::new(crate::plan::GatherNode {
            input: make_partial(),
            workers: 2,
            single_copy: false,
            merge: vec![sort_key.clone()],
            hidden: false,
            serial: Vec::new(),
            append_aware: false,
        })),
        outs(2),
    );
    gathered.vars = vec![col(1, 2), agg_expr.clone()];
    let mut sorted_g = PlanNode::new(
        NodeKind::Sort(Box::new(crate::plan::SortNode {
            input: gathered,
            keys: vec![sort_key],
            limit: None,
            presorted: 0,
        })),
        outs(2),
    );
    sorted_g.vars = vec![col(1, 2), agg_expr.clone()];
    let mut final_agg_g = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            split: AggSplit::Final,
            strategy: AggStrategy::Sorted,
            input: sorted_g,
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
    final_agg_g.vars = vec![col(1, 2), agg_expr];
    let mut plan_g = plan_of(final_agg_g);
    finalize(&mut plan_g).expect("finalize sort->gather");
    let NodeKind::Aggregate(fa) = &plan_g.root.kind else {
        panic!("root is not final aggregate");
    };
    assert_eq!(fa.group_keys[0].kind, ExprKind::InputRef(1));
    assert_eq!(fa.aggs.len(), 1);
    let NodeKind::Sort(sn) = &fa.input.kind else {
        panic!("final input is not sort");
    };
    assert_eq!(sn.keys[0].expr.kind, ExprKind::InputRef(0));
    let NodeKind::Gather(gn) = &sn.input.kind else {
        panic!("sort input is not gather");
    };
    assert_eq!(gn.merge[0].expr.kind, ExprKind::InputRef(1));
    assert!(verify_executable(&plan_g).is_ok());
}

#[test]
fn unwrap_redundant_null_case_collapses_scalar_identity_only() {
    let mk_case = |nt_arg: BoundExpr, row_semantics: bool, default: BoundExpr, node_ty: TypeId| {
        BoundExpr::new(
            ExprKind::Case(Box::new(CaseExpr {
                arg: None,
                arms: vec![CaseArm {
                    cond: BoundExpr::new(
                        ExprKind::NullTest(Box::new(NullTest { arg: nt_arg, is_null: true, row_semantics })),
                        TypeId::BOOL,
                    ),
                    result: BoundExpr::null(node_ty),
                }],
                default: Some(Box::new(default)),
            })),
            node_ty,
        )
    };
    let x = BoundExpr::input_ref(0, TypeId::RECORD);
    let y = BoundExpr::input_ref(1, TypeId::RECORD);

    // Matching scalar non-row-semantics identity collapses to `x`.
    assert_eq!(unwrap_redundant_null_case(mk_case(x.clone(), false, x.clone(), TypeId::RECORD)), x);
    // `row_semantics: true` must stay wrapped.
    let row_sem = mk_case(x.clone(), true, x.clone(), TypeId::RECORD);
    assert_eq!(unwrap_redundant_null_case(row_sem.clone()), row_sem);
    // Non-matching default (e.g., tableoid test around ROW(...)) must stay wrapped.
    let diff_def = mk_case(x.clone(), false, y, TypeId::RECORD);
    assert_eq!(unwrap_redundant_null_case(diff_def.clone()), diff_def);
    // Mismatched node type vs default type must stay wrapped.
    let diff_ty = mk_case(x.clone(), false, x, TypeId::TEXT);
    assert_eq!(unwrap_redundant_null_case(diff_ty.clone()), diff_ty);
}

#[test]
fn grouping_expr_preserves_exprs_through_finalize() {
    let s = scan(1, 2);
    let agg_expr = count_expr(col(1, 2));
    let mut agg = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            strategy: AggStrategy::Hashed,
            split: Default::default(),
            input: s,
            group_keys: vec![col(1, 1)],
            aggs: vec![AggCall {
                agg: 2108,
                name: "sum".into(),
                args: vec![col(1, 2)],
                direct_args: Vec::new(),
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                result_type: TypeId::INT8,
                arg_types: vec![TypeId::INT4],
            }],
            grouping_sets: Some(vec![vec![0], vec![]]),
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            expected_groups: vec![1.0],
            having: None,
        })),
        outs(3),
    );
    agg.vars = vec![col(1, 1), agg_expr];
    let carried = vec![BoundExpr::constant(Datum::Int4(42), TypeId::INT4)];
    let grouping = BoundExpr::new(
        ExprKind::Grouping(Box::new(GroupingExpr {
            args: vec![0],
            exprs: carried.clone(),
            mask_slot: None,
            levels_up: 0,
        })),
        TypeId::INT4,
    );
    let root = project(agg, vec![grouping], outs(1));
    let mut plan = plan_of(root);
    finalize(&mut plan).expect("finalize");
    let NodeKind::Project(p) = &plan.root.kind else {
        panic!("root is not a project");
    };
    assert_eq!(
        p.exprs[0].kind,
        ExprKind::Grouping(Box::new(GroupingExpr {
            args: vec![0],
            exprs: carried,
            mask_slot: Some(2),
            levels_up: 0,
        }))
    );
}
