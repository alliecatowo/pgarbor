use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::plan::{
    ForeignScan, GatherNode, IndexBounds, IndexOnly, IndexRef, IndexScan, OutCol, ResultNode,
    ScanDirection, SeqScan, SortKeySpec, SortNode, TableRef,
};
use pgarbor_catalog::testing;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::TypeId;

pub(super) fn seq_scan(oid: Oid, name: &str, alias: &str, rows: f64, total: f64) -> PlanNode {
    let table = TableRef {
        check_as: None, select_cols: Vec::new(), select_acl: None, oid,
        schema: "public".into(), name: name.into(), alias: alias.into(),
        ncols: 1, col_types: vec![TypeId::INT4],
    };
    let mut node = PlanNode::new(
        NodeKind::SeqScan(SeqScan {
            table, filter: None, with_rowid: false, system: Vec::new(),
            needed: Vec::new(), sample: None, tid: None,
        }),
        vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
    );
    node.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 8 };
    node
}

fn gather_node(input: PlanNode, workers: u32, merge: Vec<SortKeySpec>) -> PlanNode {
    PlanNode::new(
        NodeKind::Gather(Box::new(GatherNode {
            input, workers, single_copy: false, merge, hidden: false,
            serial: Vec::new(), append_aware: true,
        })),
        vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
    )
}

fn subplan_expr(plan_id: u32) -> BoundExpr {
    BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id, kind: SubLinkKind::Scalar, test: None, ops: Vec::new(),
            eq_ops: Vec::new(), args: Vec::new(), use_hash: false, unknown_eq_false: false,
        })),
        TypeId::INT4,
    )
}

fn make_initplan(id: u32) -> SubPlanDef {
    let plan = PlanNode::new(
        NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
        Vec::new(),
    );
    SubPlanDef {
        id, plan_num: id, kind: SubLinkKind::Scalar, plan, n_params: 0,
        is_initplan: true, volatility: Volatility::Immutable,
    }
}

fn make_inner_append(plan_id: u32, leaf_level: u32, alias: &str, with_vars: bool) -> PlanNode {
    let mut s1 = seq_scan(100, "listp_12_1", alias, 5.0, 10.0);
    s1.level = leaf_level;
    if with_vars {
        s1.vars = vec![BoundExpr::column(0, 1, 1, TypeId::INT4)];
    }
    if let NodeKind::SeqScan(s) = &mut s1.kind {
        s.filter = Some(subplan_expr(plan_id));
    }
    let mut inner = PlanNode::new(
        NodeKind::Append(AppendNode { children: vec![s1], ..AppendNode::default() }),
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
    );
    inner.est = Estimate { startup_cost: 0.0, total_cost: 10.0, rows: 5.0, width: 8 };
    inner
}

#[test]
fn restore_nested_append_levels_supports_gather_merge_and_deferred() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions::default(),
        rows_written: None, notices: Default::default(), functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    st.subplans = vec![make_initplan(0), make_initplan(1)];
    let mk_outer = || {
        PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![make_inner_append(0, 1, "l1", true), make_inner_append(1, 2, "l2", true)],
                ..AppendNode::default()
            }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        )
    };

    let mut gnode = gather_node(mk_outer(), 2, Vec::new());
    assert!(nested_append_outer(&gnode).is_some());
    restore_nested_append_levels(&st, &mut gnode);
    let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
    let NodeKind::Append(outer_app) = &g.input.kind else { panic!("expected outer Append") };
    assert_eq!((outer_app.children[0].level, outer_app.children[1].level), (2, 1));
    assert!(has_append_rotation(&g.input));

    let key = SortKeySpec { expr: BoundExpr::input_ref(0, TypeId::INT4), descending: false, nulls_first: false, collation: 0, using_op: None };
    let sort = PlanNode::new(
        NodeKind::Sort(Box::new(SortNode { input: mk_outer(), keys: vec![key.clone()], limit: None, presorted: 0 })),
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
    );
    let mut gm = gather_node(sort, 2, vec![key]);
    assert!(nested_append_outer(&gm).is_some());
    restore_nested_append_levels(&st, &mut gm);
    let NodeKind::Gather(gm_n) = &gm.kind else { panic!("expected Gather Merge") };
    let NodeKind::Sort(sn) = &gm_n.input.kind else { panic!("expected Sort") };
    let NodeKind::Append(gm_app) = &sn.input.kind else { panic!("expected Append") };
    assert_eq!((gm_app.children[0].level, gm_app.children[1].level), (2, 1));
    assert!(has_append_rotation(&sn.input));

    let mut deferred = mk_outer();
    deferred.hints.deferred_gather = Some(Box::new(crate::parallel::DeferredGatherSpec {
        workers: 2, single_copy: false, is_merge: false, hidden: false,
        serial: Vec::new(), append_aware: true, est: deferred.est, split_agg: None,
    }));
    restore_nested_append_levels(&st, &mut deferred);
    let NodeKind::Append(deferred_app) = &deferred.kind else { panic!("expected deferred Append") };
    assert_eq!((deferred_app.children[0].level, deferred_app.children[1].level), (2, 1));
    Ok(())
}

#[test]
fn align_nested_append_aliases_handles_2_1_rotation_count_star_and_extra_scans() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions::default(),
        rows_written: None, notices: Default::default(), functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    st.subplans = vec![make_initplan(0), make_initplan(1)];
    st.range_names = vec![
        vec![],
        vec![("l2".into(), vec!["a".into()])],
        vec![("l1".into(), vec!["a".into()])],
    ];
    // Original levels [2, 1] rotate left to [1, 2] (ascending), and empty `node.vars` mirrors
    // `SELECT count(*) FROM p`.
    let outer = PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![make_inner_append(0, 2, "l1", false), make_inner_append(1, 1, "l2", false)],
            ..AppendNode::default()
        }),
        vec![OutCol { name: "count".into(), ty: TypeId::INT8 }],
    );
    let mut gnode = gather_node(outer, 2, Vec::new());
    restore_nested_append_levels(&st, &mut gnode);
    let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
    let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
    assert_eq!((app.children[0].level, app.children[1].level), (1, 2));
    assert!(has_append_rotation(&g.input));

    align_nested_append_aliases(&mut st, &mut gnode);
    let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
    assert!(!has_append_rotation(&g.input));
    let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
    assert_eq!(leaf_aliases(&app.children[0]), vec!["l1"]);
    assert_eq!(leaf_aliases(&app.children[1]), vec!["l2"]);
    assert_eq!((st.range_names[1][0].0.as_str(), st.range_names[2][0].0.as_str()), ("l1", "l2"));

    let table = TableRef {
        check_as: None, select_cols: Vec::new(), select_acl: None, oid: 100,
        schema: "public".into(), name: "p".into(), alias: "p_idx".into(),
        ncols: 1, col_types: vec![TypeId::INT4],
    };
    let mut ios = PlanNode::new(
        NodeKind::IndexScan(IndexScan {
            table: table.clone(),
            index: IndexRef { oid: 200, name: "p_i".into(), unique: false, primary: false, nulls_not_distinct: false, keys: Vec::new() },
            bounds: IndexBounds::default(), index_cond: Vec::new(), tested: Vec::new(),
            recheck_index_cond: false, filter: None, direction: ScanDirection::Forward,
            with_rowid: false, system: Vec::new(), needed: Vec::new(), method: None,
            index_only: Some(IndexOnly { columns: Vec::new(), all_returnable: true, listed: None }),
        }),
        Vec::new(),
    );
    ios.level = 1;
    let mut fscan = PlanNode::new(
        NodeKind::ForeignScan(Box::new(ForeignScan {
            table: TableRef { alias: "p_fdw".into(), ..table },
            with_rowid: false, system: Vec::new(), filter: None, explain: Vec::new(), file_size: None,
        })),
        Vec::new(),
    );
    fscan.level = 2;
    assert_eq!(leaf_aliases(&ios), vec!["p_idx"]);
    assert_eq!(leaf_aliases(&fscan), vec!["p_fdw"]);
    let (mut updates, mut idx) = (Vec::new(), 0);
    assign_leaf_aliases(&mut ios, &["p_idx_new".into()], &mut idx, &st.range_names, &mut updates);
    idx = 0;
    assign_leaf_aliases(&mut fscan, &["p_fdw_new".into()], &mut idx, &st.range_names, &mut updates);
    assert_eq!(leaf_aliases(&ios), vec!["p_idx_new"]);
    assert_eq!(leaf_aliases(&fscan), vec!["p_fdw_new"]);
    Ok(())
}

#[test]
fn align_nested_append_aliases_handles_three_equal_cost_children() -> Result<()> {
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
    st.subplans = vec![make_initplan(0), make_initplan(1), make_initplan(2)];
    // Original children have levels [3, 2, 1] and aliases ["l1", "l2", "l3"].
    // `name_ranges` names entries by level, so after `rotate_left(1)` the rotated
    // children at positions [0, 1, 2] have levels [2, 1, 3] and aliases ["l2", "l3", "l1"].
    st.range_names = vec![
        vec![],
        vec![("l3".into(), vec!["a".into()])],
        vec![("l2".into(), vec!["a".into()])],
        vec![("l1".into(), vec!["a".into()])],
    ];
    let outer = PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![
                make_inner_append(0, 3, "l1", false),
                make_inner_append(1, 2, "l2", false),
                make_inner_append(2, 1, "l3", false),
            ],
            ..AppendNode::default()
        }),
        vec![OutCol { name: "count".into(), ty: TypeId::INT8 }],
    );
    let mut gnode = gather_node(outer, 3, Vec::new());
    restore_nested_append_levels(&st, &mut gnode);
    let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
    let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
    assert_eq!(
        (app.children[0].level, app.children[1].level, app.children[2].level),
        (2, 1, 3)
    );
    assert!(has_append_rotation(&g.input));

    align_nested_append_aliases(&mut st, &mut gnode);
    let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
    assert!(!has_append_rotation(&g.input));
    let NodeKind::Append(app) = &g.input.kind else { panic!("expected Append") };
    // With the old `(i + 1) % 3` bug, these came back as ["l3", "l1", "l2"].
    assert_eq!(leaf_aliases(&app.children[0]), vec!["l1"]);
    assert_eq!(leaf_aliases(&app.children[1]), vec!["l2"]);
    assert_eq!(leaf_aliases(&app.children[2]), vec!["l3"]);
    assert_eq!(
        (
            st.range_names[2][0].0.as_str(),
            st.range_names[1][0].0.as_str(),
            st.range_names[3][0].0.as_str(),
        ),
        ("l1", "l2", "l3")
    );
    Ok(())
}

#[test]
fn resolve_scan_rt_walks_subplan_test_and_args_and_skips_sublink() {
    let range_names = vec![
        vec![],
        vec![("t1".into(), vec!["a".into()])],
    ];
    let subplan_with_local_test = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Any,
            test: Some(Box::new(BoundExpr::column(0, 9, 1, TypeId::INT4))),
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: vec![BoundExpr::column(1, 7, 1, TypeId::INT4)],
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    assert_eq!(first_local_rt(&subplan_with_local_test), Some(9));
    let mut scan = seq_scan(100, "t", "t1", 5.0, 10.0);
    scan.level = 1;
    if let NodeKind::SeqScan(s) = &mut scan.kind {
        s.filter = Some(subplan_with_local_test.clone());
    }
    assert_eq!(resolve_scan_rt(&scan, &range_names), Some(9));

    let mut scan_no_alias_match = seq_scan(100, "t", "unlisted", 5.0, 10.0);
    scan_no_alias_match.level = 1;
    if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
        s.filter = Some(subplan_with_local_test);
    }
    assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), Some(9));

    let subplan_with_outer_test_and_local_arg = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Any,
            test: Some(Box::new(BoundExpr::column(1, 9, 1, TypeId::INT4))),
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: vec![BoundExpr::column(0, 8, 1, TypeId::INT4)],
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    assert_eq!(first_local_rt(&subplan_with_outer_test_and_local_arg), Some(8));
    if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
        s.filter = Some(subplan_with_outer_test_and_local_arg);
    }
    assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), Some(8));

    let subplan_outer_only = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Any,
            test: Some(Box::new(BoundExpr::column(1, 9, 1, TypeId::INT4))),
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: vec![BoundExpr::column(1, 7, 1, TypeId::INT4)],
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    assert_eq!(first_local_rt(&subplan_outer_only), None);
    if let NodeKind::SeqScan(s) = &mut scan.kind {
        s.filter = Some(subplan_outer_only.clone());
    }
    assert_eq!(resolve_scan_rt(&scan, &range_names), Some(1));
    if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
        s.filter = Some(subplan_outer_only.clone());
    }
    assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), None);

    let and_filter = BoundExpr::new(
        ExprKind::Bool(Box::new(pgarbor_sql::ir::BoolExpr {
            op: pgarbor_sql::ir::BoolOp::And,
            args: vec![subplan_outer_only, BoundExpr::column(0, 3, 1, TypeId::INT4)],
        })),
        TypeId::BOOL,
    );
    if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
        s.filter = Some(and_filter);
    }
    assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), Some(3));

    // Verify canonical `for_each_child` traversal on `ExprKind::SubLink`:
    // visits `test` (catching local `rt_index = 11`) while keeping `subquery` opaque
    // (ignoring inner `levels_up == 0` column with `rt_index = 42`).
    let mut inner_sel = pgarbor_sql::ir::BoundSelect::empty();
    inner_sel.target_list.push(pgarbor_sql::ir::TargetEntry {
        expr: BoundExpr::column(0, 42, 1, TypeId::INT4),
        name: "x".into(),
        junk: false,
        origin: None,
    });
    let inner_query = std::sync::Arc::new(pgarbor_sql::ir::BoundQuery {
        ctes: Vec::new(),
        body: pgarbor_sql::ir::QueryBody::Select(Box::new(inner_sel)),
        output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: TypeId::INT4, origin: None }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    });
    let sublink_opaque_only = BoundExpr::new(
        ExprKind::SubLink(Box::new(pgarbor_sql::ir::SubLink {
            kind: SubLinkKind::Any,
            test: Some(Box::new(BoundExpr::column(1, 11, 1, TypeId::INT4))),
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: inner_query.clone(),
        })),
        TypeId::BOOL,
    );
    assert_eq!(first_local_rt(&sublink_opaque_only), None);
    let sublink_local_test = BoundExpr::new(
        ExprKind::SubLink(Box::new(pgarbor_sql::ir::SubLink {
            kind: SubLinkKind::Any,
            test: Some(Box::new(BoundExpr::column(0, 11, 1, TypeId::INT4))),
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: inner_query,
        })),
        TypeId::BOOL,
    );
    assert_eq!(first_local_rt(&sublink_local_test), Some(11));
    if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
        s.filter = Some(sublink_opaque_only);
    }
    assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), None);
    if let NodeKind::SeqScan(s) = &mut scan_no_alias_match.kind {
        s.filter = Some(sublink_local_test);
    }
    assert_eq!(resolve_scan_rt(&scan_no_alias_match, &range_names), Some(11));
}
