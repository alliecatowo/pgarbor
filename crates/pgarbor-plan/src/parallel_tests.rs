use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::plan::{LimitNode, ResultNode, SubPlanDef};
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::TypeId;

fn subplan_expr(plan_id: u32) -> BoundExpr {
    BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id,
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::INT4,
    )
}

fn gathered_result() -> PlanNode {
    let input = PlanNode::new(
        NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
        Vec::new(),
    );
    gather(input, 2, false, Vec::new(), false, true)
}

#[test]
fn initplan_with_gather_and_limit_is_parallel_safe_when_broadcastable() -> Result<()> {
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
    let safe_def = SubPlanDef {
        id: 0,
        plan_num: 0,
        kind: SubLinkKind::Scalar,
        plan: gathered_result(),
        n_params: 0,
        is_initplan: true,
        volatility: Volatility::Immutable,
    };
    let limited_scalar = SubPlanDef {
        id: 1,
        plan_num: 1,
        kind: SubLinkKind::Scalar,
        plan: PlanNode::new(
            NodeKind::Limit(Box::new(LimitNode {
                input: gathered_result(),
                count: Some(BoundExpr::constant(pgarbor_types::Datum::Int8(1), TypeId::INT8)),
                offset: None,
                with_ties: false,
                ties_keys: Vec::new(),
            })),
            Vec::new(),
        ),
        n_params: 0,
        is_initplan: true,
        volatility: Volatility::Immutable,
    };
    let limited_any = SubPlanDef {
        id: 2,
        plan_num: 2,
        kind: SubLinkKind::Any,
        plan: limited_scalar.plan.clone(),
        n_params: 0,
        is_initplan: true,
        volatility: Volatility::Immutable,
    };
    st.subplans = vec![safe_def, limited_scalar, limited_any];
    assert!(is_parallel_safe(&st, &subplan_expr(0)));
    assert!(is_parallel_safe(&st, &subplan_expr(1)));
    assert!(!is_parallel_safe(&st, &subplan_expr(2)));
    Ok(())
}

#[test]
fn correlated_subplan_is_not_parallel_safe() -> Result<()> {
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
    let result = || {
        PlanNode::new(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            Vec::new(),
        )
    };
    st.subplans = vec![
        SubPlanDef {
            id: 0,
            plan_num: 0,
            kind: SubLinkKind::Exists,
            plan: result(),
            n_params: 0,
            is_initplan: false,
            volatility: Volatility::Immutable,
        },
        SubPlanDef {
            id: 1,
            plan_num: 1,
            kind: SubLinkKind::Exists,
            plan: result(),
            n_params: 1,
            is_initplan: false,
            volatility: Volatility::Immutable,
        },
    ];
    let with_args = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Exists,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)],
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    assert!(!is_parallel_safe(&st, &with_args));
    assert!(!is_parallel_safe(&st, &subplan_expr(1)));
    assert!(is_parallel_safe(&st, &subplan_expr(0)));
    Ok(())
}

fn simple_seq_scan(oid: u32, name: &str, alias: &str, rows: f64, total: f64) -> PlanNode {
    let mut n = PlanNode::new(
        NodeKind::SeqScan(crate::plan::SeqScan {
            table: crate::plan::TableRef {
                oid,
                schema: "public".into(),
                name: name.into(),
                alias: alias.into(),
                ncols: 1,
                col_types: vec![TypeId::INT4],
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
            },
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: vec![true],
            sample: None,
            tid: None,
        }),
        vec![crate::plan::OutCol { name: "x".into(), ty: TypeId::INT4 }],
    );
    n.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 4 };
    n
}

#[test]
fn parallelize_strips_hints_in_ctes() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions::default(), rows_written: None, notices: Default::default(), functions: Default::default() };
    let st = PlannerState::new(&ctx);
    let hinted = || { let mut n = simple_seq_scan(100, "t", "t", 10.0, 100.0); n.hints.deferred_gather = Some(Box::new(DeferredGatherSpec { workers: 2, single_copy: false, is_merge: false, hidden: false, serial: Vec::new(), append_aware: false, est: n.est, split_agg: None })); n };
    let mut plan = Plan { kind: PlanKind::Select, root: hinted(), subplans: Vec::new(), ctes: Vec::new(), output: Vec::new(), param_types: Vec::new(), view_access: Vec::new(), depends_on_role: false, deps: Default::default(), unscanned: Vec::new(), partitioned: Vec::new(), catalog_version: Default::default() };
    plan.ctes.push(crate::plan::CteDef { id: 0, name: "q".into(), body: crate::plan::CteBodyPlan::Query(hinted()), columns: Vec::new(), materialize: true });
    plan.ctes.push(crate::plan::CteDef { id: 1, name: "r".into(), body: crate::plan::CteBodyPlan::Recursive { non_recursive: hinted(), recursive: hinted(), union_all: true, collations: Vec::new() }, columns: Vec::new(), materialize: true });
    parallelize(&st, &mut plan)?;
    assert!(plan.root.hints.deferred_gather.is_none());
    let crate::plan::CteBodyPlan::Query(q) = &plan.ctes[0].body else { panic!("expected Query") };
    assert!(q.hints.deferred_gather.is_none());
    let crate::plan::CteBodyPlan::Recursive { non_recursive: nr, recursive: r, .. } = &plan.ctes[1].body else { panic!("expected Recursive") };
    assert!(nr.hints.deferred_gather.is_none() && r.hints.deferred_gather.is_none());
    Ok(())
}

#[test]
fn parallelize_preserves_native_gather_under_distinct() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: opts, rows_written: None, notices: Default::default(), functions: Default::default() };
    let st = PlannerState::new(&ctx);

    let scan = simple_seq_scan(100, "t", "t", 10000.0, 500.0);
    let partial_d = PlanNode::new(
        NodeKind::Distinct(Box::new(crate::plan::DistinctNode { strategy: crate::plan::DistinctStrategy::Hashed, input: scan, key_slots: vec![0], collations: vec![0] })),
        vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
    );
    let gathered = gather(partial_d, 2, false, Vec::new(), false, false);
    let final_d = PlanNode::new(
        NodeKind::Distinct(Box::new(crate::plan::DistinctNode { strategy: crate::plan::DistinctStrategy::Hashed, input: gathered, key_slots: vec![0], collations: vec![0] })),
        vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
    );
    let mut plan = Plan { kind: PlanKind::Select, root: final_d, subplans: Vec::new(), ctes: Vec::new(), output: Vec::new(), param_types: Vec::new(), view_access: Vec::new(), depends_on_role: false, deps: Default::default(), unscanned: Vec::new(), partitioned: Vec::new(), catalog_version: Default::default() };
    parallelize(&st, &mut plan)?;

    let NodeKind::Distinct(top) = &plan.root.kind else { panic!("expected top Distinct") };
    let NodeKind::Gather(g) = &top.input.kind else { panic!("expected single Gather below top Distinct") };
    assert_eq!(g.workers, 2);
    let NodeKind::Distinct(part) = &g.input.kind else { panic!("expected partial Distinct below Gather") };
    assert_eq!(part.strategy, crate::plan::DistinctStrategy::Hashed);
    assert!(matches!(part.input.kind, NodeKind::SeqScan(_)));
    Ok(())
}
