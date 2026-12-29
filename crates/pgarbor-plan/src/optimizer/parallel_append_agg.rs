//! Pre-`setrefs` pushdown of `Partial HashAggregate` below `Parallel Append` inside `Gather [Merge]`.
//!
//! Covers PG 18.7 `partition_aggregate:1207` (sub-partitions), `1281`, `1387`, and `1424`, while
//! keeping `Partial HashAggregate -> Parallel Append` for `partition_aggregate:1463, 1497`
//! (`patype == FULL` with any nonpartial `parallel_workers = 0` partition) and whenever nonpartial
//! scheduling makes pushing more expensive than aggregating above `Parallel Append`.
//!
//! Running before `explain::annotate_plan` and `setrefs::finalize` mirrors
//! [`crate::partition_agg::split_partial`]: clearing `Append::rels` lets
//! `explain_names::name_ranges` naturally skip the parent alias, and EXPLAIN annotation computes
//! `Group Key`, `Output`, and `Sort Key` directly from each pushed-down branch's own alias.

use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, Estimate, NodeKind, PlanNode};

#[path = "parallel_post.rs"]
pub(crate) mod parallel_post;

pub(crate) use parallel_post::{
    align_nested_append_aliases, clear_append_rotation, is_simple_agg,
    nested_append_has_distinct_initplans, restore_nested_append_levels,
    split_gather_append_initplans, wrap_partitionwise_simple_agg_sort,
};

/// Push eligible `Partial HashAggregate` nodes beneath `Append` directly inside `Gather [Merge]`.
pub(crate) fn push(st: &PlannerState<'_>, root: &mut PlanNode) {
    if !st.ctx.options.enable_partitionwise_aggregate {
        return;
    }
    push_node(st, root);
}

fn push_node(st: &PlannerState<'_>, node: &mut PlanNode) {
    for child in node.children_mut() {
        push_node(st, child);
    }
    let NodeKind::Gather(g) = &mut node.kind else { return };
    if g.single_copy || !g.append_aware {
        return;
    }
    let target = match &mut g.input.kind {
        NodeKind::Sort(s) if s.limit.is_none() => &mut s.input,
        _ => &mut g.input,
    };
    let Some((is_full_pw, any_nonpartial, per_row_cost, partial_rows, partial_total, app_ref)) =
        inspect_partial_agg_append(st, target)
    else {
        return;
    };
    // PG 18.7 `planner.c:7604, 8382`: for FULL partitionwise aggregation,
    // `create_partial_grouping_paths` skips any child that has no partial path
    // (`parallel_workers = 0`), invalidating partial partitionwise grouping
    // (`partition_aggregate:1463, 1497`).
    if is_full_pw && any_nonpartial {
        target.hints.full_part_agg = false;
        return;
    }
    // When PARTIAL partitionwise aggregation mixes nonpartial and partial children (or all
    // nonpartial), compare parallel-aware Append cost of pushing vs keeping `Partial HashAggregate`
    // above `Append`.
    if any_nonpartial
        && !partial_agg_push_is_cheaper(st, app_ref, g.workers, per_row_cost, partial_rows, partial_total)
    {
        target.hints.full_part_agg = false;
        return;
    }
    let empty_app = || PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
    let mut partial = std::mem::replace(target, empty_app());
    let partial_est = partial.est;
    let partial_level = partial.level;
    let NodeKind::Aggregate(mut agg) = partial.kind else {
        *target = partial;
        return;
    };
    let raw_input = std::mem::replace(&mut agg.input, empty_app());
    let (mut app, proj_shell) = match raw_input.kind {
        NodeKind::Project(mut p) => {
            let below = std::mem::replace(&mut p.input, empty_app());
            let NodeKind::Append(app) = below.kind else {
                p.input = below;
                agg.input = PlanNode { kind: NodeKind::Project(p), ..raw_input };
                partial.kind = NodeKind::Aggregate(agg);
                *target = partial;
                return;
            };
            (
                app,
                Some(PlanNode {
                    kind: NodeKind::Project(p),
                    out: raw_input.out,
                    est: raw_input.est,
                    props: raw_input.props,
                    hints: raw_input.hints,
                    vars: raw_input.vars,
                    ordering: raw_input.ordering,
                    level: raw_input.level,
                }),
            )
        }
        NodeKind::Append(app) => (app, None),
        _ => {
            agg.input = raw_input;
            partial.kind = NodeKind::Aggregate(agg);
            *target = partial;
            return;
        }
    };
    let partial_out = std::mem::take(&mut partial.out);
    let partial_vars = std::mem::take(&mut partial.vars);
    let total_rows: f64 = app.children.iter().map(|c| c.est.rows.max(1.0)).sum::<f64>().max(1.0);
    let app_cost = app.children.iter().map(|c| c.est.total_cost).sum::<f64>();
    let agg_overhead = (partial_est.total_cost - app_cost).max(0.0);
    let mut children = Vec::with_capacity(app.children.len());
    for child in std::mem::take(&mut app.children) {
        let share = (child.est.rows.max(1.0) / total_rows).min(1.0);
        let child_est = child.est;
        let input = match &proj_shell {
            Some(proj) => {
                let mut pr = proj.clone();
                pr.est = Estimate {
                    rows: child_est.rows,
                    startup_cost: child_est.startup_cost,
                    total_cost: child_est.total_cost,
                    width: pr.est.width,
                };
                if let NodeKind::Project(pn) = &mut pr.kind {
                    pn.input = child;
                }
                pr
            }
            None => child,
        };
        let mut one_agg = agg.clone();
        one_agg.input = input;
        one_agg.expected_groups = vec![(partial_est.rows * share).ceil().max(1.0)];
        let est_total = if any_nonpartial {
            child_est.total_cost + per_row_cost * child_est.rows.max(1.0)
        } else {
            child_est.total_cost + agg_overhead * share
        };
        let mut one_node = PlanNode::new(NodeKind::Aggregate(one_agg), partial_out.clone());
        one_node.level = partial_level;
        one_node.vars = partial_vars.clone();
        one_node.ordering = Vec::new();
        one_node.est = Estimate {
            startup_cost: est_total,
            total_cost: est_total,
            rows: (partial_est.rows * share).ceil().max(1.0),
            width: partial_est.width,
        };
        children.push(one_node);
    }
    let mut app_node = PlanNode::new(
        NodeKind::Append(AppendNode {
            children,
            merge: Vec::new(),
            rels: Vec::new(),
            prune: None,
            removed: 0,
            partitionwise: false,
        }),
        partial_out,
    );
    app_node.level = partial_level;
    app_node.vars = partial_vars;
    app_node.ordering = Vec::new();
    app_node.est = partial_est;
    crate::parallel::dearest_first(&mut app_node);
    *target = app_node;
}

fn inspect_partial_agg_append<'a>(
    st: &PlannerState<'_>,
    partial_node: &'a PlanNode,
) -> Option<(bool, bool, f64, f64, f64, &'a AppendNode)> {
    let NodeKind::Aggregate(a) = &partial_node.kind else { return None };
    if a.split != AggSplit::Partial
        || a.strategy != AggStrategy::Hashed
        || a.group_keys.is_empty()
        || a.grouping_sets.is_some()
        || a.having.is_some()
    {
        return None;
    }
    let sub = |e: &BoundExpr| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)));
    if a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter())).chain(&a.group_keys).any(sub) {
        return None;
    }
    let input = match &a.input.kind {
        NodeKind::Project(p)
            if p.shown.is_none()
                && p.scan.is_none()
                && !p.exprs.iter().any(|e| sub(e) || crate::pushdown::is_volatile(e)) =>
        {
            &p.input
        }
        _ => &a.input,
    };
    let NodeKind::Append(app) = &input.kind else { return None };
    if app.prune.is_some() || !app.merge.is_empty() || app.children.len() < 2 {
        return None;
    }
    let first_leaf_oid = app.children.first().and_then(|c| {
        let mut scans = Vec::new();
        c.driving_scans(&mut scans);
        scans.first().and_then(|s| match &s.kind {
            NodeKind::SeqScan(ss) => Some(ss.table.oid),
            NodeKind::IndexScan(ss) => Some(ss.table.oid),
            NodeKind::BitmapHeapScan(ss) => Some(ss.table.oid),
            _ => None,
        })
    });
    let is_full_pw = partial_node.hints.full_part_agg
        || first_leaf_oid.is_some_and(|oid| is_full_partkey_exprs(st, oid, &a.group_keys));
    let any_np = app.children.iter().any(|c| is_nonpartial_append_child(st, c));
    Some((
        is_full_pw,
        any_np,
        partial_agg_per_row_cost(st, a),
        partial_node.est.rows,
        partial_node.est.total_cost,
        app,
    ))
}

fn partial_agg_push_is_cheaper(
    st: &PlannerState<'_>,
    app: &AppendNode,
    workers: u32,
    per_row_cost: f64,
    partial_rows: f64,
    partial_total: f64,
) -> bool {
    let mut nonpartial_totals = Vec::new();
    let mut partial_sum = 0.0_f64;
    for child in &app.children {
        let c_total = child.est.total_cost + per_row_cost * child.est.rows.max(1.0);
        if is_nonpartial_append_child(st, child) {
            nonpartial_totals.push(c_total);
        } else {
            partial_sum += c_total;
        }
    }
    nonpartial_totals.sort_by(|a, b| b.total_cmp(a));
    let pushed_total = crate::append::append_nonpartial_cost(&nonpartial_totals, workers.max(1))
        + partial_sum
        + 0.5 * crate::cost::cpu_tuple_cost() * partial_rows.max(1.0);
    pushed_total < partial_total
}

fn is_nonpartial_append_child(st: &PlannerState<'_>, child: &PlanNode) -> bool {
    let mut scans = Vec::new();
    child.driving_scans(&mut scans);
    !scans.is_empty()
        && scans.iter().all(|s| match &s.kind {
            NodeKind::SeqScan(ss) => crate::parallel::workers_option_for(st, ss.table.oid) == Some(0),
            NodeKind::IndexScan(ss) => crate::parallel::workers_option_for(st, ss.table.oid) == Some(0),
            _ => false,
        })
}

fn partial_agg_per_row_cost(st: &PlannerState<'_>, agg: &AggregateNode) -> f64 {
    let work: f64 = agg
        .aggs
        .iter()
        .map(|c| {
            1.0 + c
                .args
                .iter()
                .map(|arg| crate::qual_order::per_row(st.ctx.env, &st.subplans, arg))
                .sum::<f64>()
        })
        .sum();
    (agg.group_keys.len() as f64 + work) * crate::cost::cpu_operator_cost()
}

fn is_full_partkey_exprs(st: &PlannerState<'_>, leaf_oid: Oid, group_keys: &[BoundExpr]) -> bool {
    if group_keys.is_empty() {
        return false;
    }
    let snap = st.ctx.env.snapshot();
    let mut root_oid = leaf_oid;
    let mut seen = 0usize;
    while let Some((parent, _)) = snap.relation(root_oid).and_then(|r| r.partition_of.as_ref()) {
        if *parent == root_oid || seen > 64 {
            break;
        }
        root_oid = *parent;
        seen += 1;
    }
    if root_oid == leaf_oid {
        return false;
    }
    let Some(rel) = snap.relation(root_oid) else { return false };
    let Some(pk) = &rel.partition_key else { return false };
    if pk.columns.is_empty() || pk.columns.iter().any(|&a| a <= 0) {
        return false;
    }
    pk.columns.iter().all(|&attnum| {
        group_keys.iter().any(|k| {
            let mut e = k;
            loop {
                match &e.kind {
                    ExprKind::Cast(c) if c.plan.is_noop() => e = &c.arg,
                    ExprKind::Collate(c) => e = &c.arg,
                    _ => break,
                }
            }
            matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == attnum)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{GatherNode, OutCol, SeqScan, SortKeySpec, SortNode, TableRef};
    use pgarbor_catalog::testing;
    use pgarbor_common::Result;
    use pgarbor_types::TypeId;

    fn seq_scan(oid: Oid, name: &str, alias: &str, rows: f64, total: f64) -> PlanNode {
        let mut node = PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table: TableRef {
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                    oid,
                    schema: "public".into(),
                    name: name.into(),
                    alias: alias.into(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                },
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: Vec::new(),
                sample: None,
                tid: None,
            }),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        node.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 8 };
        node
    }

    fn gather_node(input: PlanNode, workers: u32, merge: Vec<SortKeySpec>) -> PlanNode {
        PlanNode::new(
            NodeKind::Gather(Box::new(GatherNode {
                input,
                workers,
                single_copy: false,
                merge,
                hidden: false,
                serial: Vec::new(),
                append_aware: true,
            })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        )
    }

    #[test]
    fn pushes_partial_agg_below_append_clears_rels_and_orders_dearest_first() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        opts.enable_partitionwise_aggregate = true;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let s1 = seq_scan(201, "pagg_p1", "pagg", 4000.0, 80.0);
        let s2 = seq_scan(202, "pagg_p2", "pagg", 5000.0, 100.0);
        let mut raw_app = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![s1, s2],
                merge: Vec::new(),
                rels: vec![1],
                prune: None,
                removed: 0,
                partitionwise: false,
            }),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        raw_app.est = Estimate { startup_cost: 0.0, total_cost: 180.0, rows: 9000.0, width: 8 };
        let col_x = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let mut partial = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                strategy: AggStrategy::Hashed,
                input: raw_app,
                group_keys: vec![col_x.clone()],
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: vec![30.0],
                having: None,
                split: AggSplit::Partial,
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        partial.level = 3;
        partial.vars = vec![col_x.clone()];
        partial.est = Estimate { startup_cost: 200.0, total_cost: 205.0, rows: 30.0, width: 8 };
        let key = SortKeySpec { expr: col_x, descending: false, nulls_first: false, collation: 0, using_op: None };
        let sort = PlanNode::new(
            NodeKind::Sort(Box::new(SortNode { input: partial, keys: vec![key.clone()], limit: None, presorted: 0 })),
            vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
        );
        let mut gnode = gather_node(sort, 2, vec![key]);
        push(&st, &mut gnode);
        let NodeKind::Gather(g) = &gnode.kind else { panic!("expected Gather") };
        let NodeKind::Sort(sn) = &g.input.kind else { panic!("expected Sort") };
        let NodeKind::Append(pushed) = &sn.input.kind else { panic!("expected Append below Sort") };
        assert!(pushed.rels.is_empty());
        assert_eq!(sn.input.level, 3);
        assert_eq!(sn.input.vars.len(), 1);
        assert_eq!(pushed.children.len(), 2);
        // Dearest child (pagg_p2, total=100.0) is placed first.
        let names: Vec<_> = pushed
            .children
            .iter()
            .map(|c| {
                let NodeKind::Aggregate(a) = &c.kind else { panic!("expected Aggregate") };
                assert_eq!(a.split, AggSplit::Partial);
                assert_eq!(c.level, 3);
                assert_eq!(c.vars.len(), 1);
                let NodeKind::SeqScan(ss) = &a.input.kind else { panic!("expected SeqScan") };
                ss.table.name.as_str()
            })
            .collect();
        assert_eq!(names, vec!["pagg_p2", "pagg_p1"]);
        Ok(())
    }

    #[test]
    fn skips_full_with_nonpartial_and_compares_partial_cost() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::relation::{Persistence, RelKind};
        use pgarbor_catalog::snapshot::CatalogSnapshot;

        let (mut kv, env) = testing::bootstrapped()?;
        let (mut np_oid, mut p_oid) = (0, 0);
        let mk_spec = |name: &str, options: Vec<String>| CreateTableSpec {
            namespace: 2200,
            name: name.into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x", TypeId::INT4)],
            constraints: Vec::new(),
            options,
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        testing::run(&mut kv, &env, |t| {
            np_oid = t.create_table(&mk_spec("np_p1", vec!["parallel_workers=0".into()]))?.expect("np").table;
            p_oid = t.create_table(&mk_spec("par_p2", Vec::new()))?.expect("par").table;
            Ok(())
        })?;
        let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 2;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        opts.enable_partitionwise_aggregate = true;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);

        let mk_gather = |full_prop: bool, partial_total: f64| {
            let s1 = seq_scan(np_oid, "np_p1", "pagg_1", 12_000.0, 174.0);
            let s2 = seq_scan(p_oid, "par_p2", "pagg_2", 4_167.0, 86.67);
            let mut app = PlanNode::new(
                NodeKind::Append(AppendNode {
                    children: vec![s1, s2],
                    merge: Vec::new(),
                    rels: vec![1],
                    prune: None,
                    removed: 0,
                    partitionwise: false,
                }),
                vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            app.est = Estimate { startup_cost: 0.0, total_cost: 323.0, rows: 12_500.0, width: 8 };
            let mut partial = PlanNode::new(
                NodeKind::Aggregate(Box::new(AggregateNode {
                    strategy: AggStrategy::Hashed,
                    input: app,
                    group_keys: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
                    aggs: Vec::new(),
                    grouping_sets: None,
                    expected_groups: vec![30.0],
                    having: None,
                    split: AggSplit::Partial,
                    rollups: Vec::new(),
                    dependent: Vec::new(),
                    key_order: Vec::new(),
                })),
                vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
            );
            if full_prop {
                partial.hints.full_part_agg = true;
            }
            partial.est = Estimate { startup_cost: partial_total, total_cost: partial_total, rows: 30.0, width: 8 };
            gather_node(partial, 2, Vec::new())
        };

        // FULL partitionwise with a `parallel_workers = 0` child keeps `Partial HashAggregate` above `Parallel Append`.
        let mut full_g = mk_gather(true, 500.0);
        push(&st, &mut full_g);
        let NodeKind::Gather(g) = &full_g.kind else { panic!("expected Gather") };
        assert!(matches!(g.input.kind, NodeKind::Aggregate(_)));
        assert!(!g.input.hints.full_part_agg);

        // PARTIAL with mixed nonpartial/partial stays above when keeping above is cheaper than pushing.
        let mut pricey_push = mk_gather(false, 250.0);
        push(&st, &mut pricey_push);
        let NodeKind::Gather(g2) = &pricey_push.kind else { panic!("expected Gather") };
        assert!(matches!(g2.input.kind, NodeKind::Aggregate(_)));

        // PARTIAL with mixed nonpartial/partial pushes below when pushing is cheaper.
        let mut cheap_push = mk_gather(false, 350.0);
        push(&st, &mut cheap_push);
        let NodeKind::Gather(g3) = &cheap_push.kind else { panic!("expected Gather") };
        assert!(matches!(g3.input.kind, NodeKind::Append(_)));
        Ok(())
    }

    #[test]
    fn split_gather_append_initplans_distinct_vs_shared_and_props() -> Result<()> {
        use crate::plan::{LimitNode, Prop, PropValue, ResultNode, SubPlanDef};
        use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
        use pgarbor_types::catalog_data::Volatility;
        use pgarbor_types::Datum;

        let (_kv, env) = testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 4;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        let ctx = PlanContext {
            env: &env, param_types: Vec::new(), param_values: None, options: opts,
            rows_written: None, notices: Default::default(), functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let mk_sub = |id: u32, with_limit: bool| {
            let res = PlanNode::new(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), Vec::new());
            let plan = if with_limit {
                PlanNode::new(NodeKind::Limit(Box::new(LimitNode {
                    input: crate::parallel::gather(res, 2, false, Vec::new(), false, true),
                    count: Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8)),
                    offset: None, with_ties: false, ties_keys: Vec::new(),
                })), Vec::new())
            } else { res };
            SubPlanDef { id, plan_num: id, kind: SubLinkKind::Scalar, plan, n_params: 0, is_initplan: true, volatility: Volatility::Immutable }
        };
        let mk_expr = |plan_id: u32| BoundExpr::new(ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id, kind: SubLinkKind::Scalar, test: None, ops: Vec::new(), eq_ops: Vec::new(), args: Vec::new(), use_hash: false, unknown_eq_false: false,
        })), TypeId::INT4);
        let make_tree = |p0: u32, p1: u32| {
            let mut s0 = seq_scan(100, "tenk1", "tenk1", 10.0, 50.0);
            s0.level = 1;
            if let NodeKind::SeqScan(s) = &mut s0.kind { s.filter = Some(mk_expr(p0)); }
            let mut s1 = seq_scan(100, "tenk1", "tenk1_1", 10.0, 50.0);
            s1.level = 2;
            if let NodeKind::SeqScan(s) = &mut s1.kind { s.filter = Some(mk_expr(p1)); }
            let app = PlanNode::new(NodeKind::Append(AppendNode { children: vec![s0, s1], ..AppendNode::default() }), vec![OutCol { name: "x".into(), ty: TypeId::INT4 }]);
            let mut g = crate::parallel::gather(app, 4, false, Vec::new(), false, true);
            g.props = vec![
                Prop { key: "Output".into(), value: PropValue::List(vec!["x".into()]) },
                Prop { key: "Sort Key".into(), value: PropValue::List(vec!["x".into()]) },
                Prop { key: "Filter".into(), value: PropValue::Text("(x > 0)".into()) },
                Prop { key: "Workers Planned".into(), value: PropValue::Int(4) },
                Prop { key: "Single Copy".into(), value: PropValue::Bool(false) },
            ];
            g
        };

        let mut const_tree = make_tree(0, 1);
        split_gather_append_initplans(&st, &[mk_sub(0, false), mk_sub(1, false)], &mut const_tree);
        assert!(matches!(const_tree.kind, NodeKind::Gather(_)));

        let mut shared_tree = make_tree(0, 0);
        split_gather_append_initplans(&st, &[mk_sub(0, true)], &mut shared_tree);
        assert!(matches!(shared_tree.kind, NodeKind::Gather(_)));

        let mut limit_tree = make_tree(0, 1);
        split_gather_append_initplans(&st, &[mk_sub(0, true), mk_sub(1, true)], &mut limit_tree);
        let NodeKind::Append(app) = &limit_tree.kind else { panic!("expected Append") };
        assert_eq!(limit_tree.props.iter().map(|p| p.key.as_str()).collect::<Vec<_>>(), vec!["Output", "Sort Key"]);
        assert_eq!((app.children.len(), app.children[0].level, app.children[1].level), (2, 1, 2));
        for (branch, expected_id) in app.children.iter().zip([0u32, 1u32]) {
            let NodeKind::Gather(g) = &branch.kind else { panic!("expected Gather") };
            let mut exprs = Vec::new();
            crate::parallel::collect_subtree_exprs(&g.input, &mut exprs);
            let mut ids = Vec::new();
            for e in exprs {
                e.walk(&mut |x: &BoundExpr| { if let ExprKind::SubPlan(sp) = &x.kind { ids.push(sp.plan_id); } true });
            }
            assert_eq!(ids, vec![expected_id]);
        }
        Ok(())
    }

    #[test]
    fn wrap_partitionwise_simple_agg_sort_workers_0_vs_2() -> Result<()> {
        use crate::plan::ProjectNode;

        let (_kv, env) = testing::bootstrapped()?;
        let make_sort = || {
            let mk_simple = |alias: &str, rows: f64, total: f64| {
                let mut agg = PlanNode::new(NodeKind::Aggregate(Box::new(AggregateNode {
                    strategy: AggStrategy::Hashed, input: seq_scan(1259, "p", alias, rows, total),
                    group_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)], aggs: Vec::new(),
                    grouping_sets: None, expected_groups: vec![10.0], having: None, split: AggSplit::Simple,
                    rollups: Vec::new(), dependent: Vec::new(), key_order: Vec::new(),
                })), vec![OutCol { name: "x".into(), ty: TypeId::INT4 }]);
                agg.est = Estimate { startup_cost: total, total_cost: total + 5.0, rows: 10.0, width: 8 };
                let agg_est = agg.est;
                let mut proj = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(agg, vec![BoundExpr::input_ref(0, TypeId::INT4)]))), vec![OutCol { name: "x".into(), ty: TypeId::INT4 }]);
                proj.est = agg_est;
                proj
            };
            let mut app = PlanNode::new(NodeKind::Append(AppendNode {
                children: vec![mk_simple("p_1", 1000.0, 100.0), mk_simple("p_2", 2000.0, 200.0)],
                partitionwise: true, ..AppendNode::default()
            }), vec![OutCol { name: "x".into(), ty: TypeId::INT4 }]);
            app.est = Estimate { startup_cost: 0.0, total_cost: 320.0, rows: 20.0, width: 8 };
            let mut hidden = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(app, vec![BoundExpr::input_ref(0, TypeId::INT4)]))), vec![OutCol { name: "x".into(), ty: TypeId::INT4 }]);
            hidden.est = Estimate { startup_cost: 0.0, total_cost: 320.0, rows: 20.0, width: 8 };
            let key = SortKeySpec { expr: BoundExpr::input_ref(0, TypeId::INT4), descending: false, nulls_first: false, collation: 0, using_op: None };
            let mut sort = PlanNode::new(NodeKind::Sort(Box::new(SortNode { input: hidden, keys: vec![key], limit: None, presorted: 0 })), vec![OutCol { name: "x".into(), ty: TypeId::INT4 }]);
            sort.est = Estimate { startup_cost: 330.0, total_cost: 335.0, rows: 20.0, width: 8 };
            sort
        };
        let run = |workers: u32| {
            let mut opts = PlanOptions::default();
            opts.parallel.workers_per_gather = workers;
            opts.parallel.setup_cost = 0.0;
            opts.parallel.tuple_cost = 0.0;
            opts.parallel.append = true;
            opts.parallel.gathermerge = true;
            let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: opts, rows_written: None, notices: Default::default(), functions: Default::default() };
            let st = PlannerState::new(&ctx);
            let mut sort = make_sort();
            wrap_partitionwise_simple_agg_sort(&st, &[], &mut sort);
            sort
        };
        assert!(matches!(run(0).kind, NodeKind::Sort(_)));
        assert!(matches!(&run(2).kind, NodeKind::Gather(g) if !g.merge.is_empty() && g.workers == 2 && g.append_aware));
        Ok(())
    }
}
