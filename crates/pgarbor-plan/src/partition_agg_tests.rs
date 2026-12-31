use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::plan::{AggSplit, OutCol, ProjectNode, ResultNode, SortNode};
use pgarbor_catalog::testing;
use pgarbor_types::TypeId;

#[test]
fn template_costs_follow_leaf_rows_and_full_parallel_append_uses_max_child() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    opts.parallel.setup_cost = 0.0;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: opts,
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    fn mk_leaf(rows: f64, total: f64) -> PlanNode {
        let mut n = PlanNode::new(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        n.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 13 };
        n
    }
    let key = SortKeySpec {
        expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    };
    let sort_shell = PlanNode::new(
        NodeKind::Sort(Box::new(SortNode {
            input: mk_leaf(1.0, 0.0),
            keys: vec![key],
            limit: None,
            presorted: 0,
        })),
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
    );
    let agg = Box::new(AggregateNode {
        strategy: AggStrategy::Sorted,
        input: mk_leaf(1.0, 0.0),
        group_keys: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
        aggs: Vec::new(),
        grouping_sets: None,
        expected_groups: vec![10.0],
        having: None,
        split: AggSplit::Simple,
        rollups: Vec::new(),
        dependent: Vec::new(),
        key_order: Vec::new(),
    });
    let mut base = PlanNode::new(NodeKind::Append(AppendNode::default()), vec![OutCol { name: "a".into(), ty: TypeId::INT4 }]);
    base.est = Estimate { startup_cost: 0.0, total_cost: 1000.0, rows: 30.0, width: 13 };
    let tpl = Template {
        aggregate: agg,
        sort: Some(sort_shell),
        project: Some(PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(mk_leaf(1.0, 0.0), Vec::new()))), Vec::new())),
        node: base,
        total_rows: 30_000.0,
        total_groups: 30.0,
        merge: Vec::new(),
    };
    let mut ests = Vec::new();
    let p1 = tpl.over(&mut st, mk_leaf(12_000.0, 185.0), &mut ests);
    let p3 = tpl.over(&mut st, mk_leaf(10_000.0, 205.0), &mut ests);
    let p2 = tpl.over(&mut st, mk_leaf(8_000.0, 164.0), &mut ests);
    assert!(p1.est.startup_cost > p3.est.startup_cost && p3.est.startup_cost > p2.est.startup_cost);
    assert!(p1.est.total_cost > p3.est.total_cost && p3.est.total_cost > p2.est.total_cost);

    let parts: Vec<std::rc::Rc<Path>> = [(12_000.0, 185.0), (7_000.0, 108.0), (6_000.0, 93.0), (3_000.0, 47.0), (2_000.0, 31.0)]
        .into_iter()
        .map(|(rows, total)| std::rc::Rc::new(Path::new(&st, Cost { startup: 0.0, total }, rows, 13.0, move |_| Ok(mk_leaf(rows, total)))))
        .collect();
    let pw_cost = estimate_full_parallel_append(
        &st,
        &parts,
        ParallelAppendEstimate { groups: 1200.0, output_rows: 400.0, keys: 3, work: 2.0, width: 29.0, workers: 2 },
    );
    assert!(pw_cost.total < 900.0, "expected parallel append cost below serial sum, got {pw_cost:?}");
    Ok(())
}

#[test]
fn split_group_without_aggs_matches_pg187_cost_group_and_merge_append() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions { enable_partitionwise_aggregate: true, ..PlanOptions::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let mk_child = |startup: f64, total: f64, rows: f64| {
        let mut n = PlanNode::new(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
        );
        n.est = Estimate { startup_cost: startup, total_cost: total, rows, width: 8 };
        n
    };
    let children = vec![
        mk_child(11.13, 12.74, 14.0),
        mk_child(11.08, 12.68, 14.0),
        mk_child(5.07, 5.71, 6.0),
    ];
    let mut append = st.new_node(
        NodeKind::Append(AppendNode {
            children,
            merge: Vec::new(),
            rels: vec![1, 2],
            prune: None,
            removed: 0,
            partitionwise: false,
        }),
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
    );
    append.est = Estimate { startup_cost: 11.13, total_cost: 31.30, rows: 34.0, width: 8 };
    let k1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let k2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let sort_keys = vec![
        SortKeySpec { expr: k1.clone(), descending: false, nulls_first: false, collation: 0, using_op: None },
        SortKeySpec { expr: k2.clone(), descending: false, nulls_first: false, collation: 0, using_op: None },
    ];
    let mut sort_node = st.new_node(
        NodeKind::Sort(Box::new(SortNode { input: append, keys: sort_keys.clone(), limit: None, presorted: 0 })),
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
    );
    sort_node.est = Estimate { startup_cost: 32.1648, total_cost: 32.2498, rows: 34.0, width: 8 };
    let mut group = st.new_node(
        NodeKind::Aggregate(Box::new(AggregateNode {
            strategy: AggStrategy::Sorted,
            input: sort_node,
            group_keys: vec![k1, k2],
            aggs: Vec::new(),
            grouping_sets: None,
            expected_groups: vec![34.0],
            having: None,
            split: AggSplit::Simple,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        })),
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }, OutCol { name: "b".into(), ty: TypeId::INT4 }],
    );
    group.est = Estimate { startup_cost: 32.1648, total_cost: 32.4198, rows: 34.0, width: 8 };
    let out = split(&mut st, group, true, false)?;
    let NodeKind::Aggregate(outer_agg) = &out.kind else { panic!("expected outer Group, got {:?}", out.kind) };
    let NodeKind::Append(ma) = &outer_agg.input.kind else { panic!("expected Merge Append, got {:?}", outer_agg.input.kind) };
    assert_eq!(ma.merge.len(), 2);
    assert_eq!(ma.children.len(), 3);
    assert!(ma.children.iter().all(|c| matches!(c.kind, NodeKind::Aggregate(_))));
    assert!(out.est.startup_cost < 32.1648, "startup should beat Sort: {}", out.est.startup_cost);
    assert!((out.est.startup_cost - 31.76).abs() < 0.05, "got {}", out.est.startup_cost);
    assert!((out.est.total_cost - 32.63).abs() < 0.05, "got {}", out.est.total_cost);
    Ok(())
}
