use super::*;
use super::parts::supports_partial_agg;

use pgarbor_catalog::testing;
use pgarbor_sql::ir::{Aggref, BoundSelect, DistinctSpec, GroupBy, TargetEntry};
use pgarbor_types::catalog_data::AggKind;

use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalNode, LogicalScan, ScanSource};
use crate::plan::{AggStrategy, NodeKind, OutCol};

fn col(attnum: i16) -> BoundExpr {
    BoundExpr::column(0, 1, attnum, TypeId::INT4)
}

fn agg(name: &str, args: Vec<BoundExpr>, star: bool) -> BoundExpr {
    BoundExpr::new(
        ExprKind::Aggref(Box::new(Aggref {
            agg: 2147,
            name: name.to_string(),
            args,
            direct_args: Vec::new(),
            kind: pgarbor_types::catalog_data::AggKind::Normal,
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star,
            variadic: false,
            levels_up: 0,
        })),
        TypeId::INT8,
    )
}

fn names() -> Vec<(String, Vec<String>)> {
    vec![(
        "t".to_string(),
        vec!["a".to_string(), "b".to_string(), "c".to_string()],
    )]
}

fn input_plan() -> LogicalPlan {
    let out = vec![
        OutCol { name: "a".to_string(), ty: TypeId::INT4 },
        OutCol { name: "b".to_string(), ty: TypeId::INT4 },
        OutCol { name: "c".to_string(), ty: TypeId::INT4 },
    ];
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::Values { rows: Vec::new() },
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        })),
        vars: vec![col(1), col(2), col(3)],
        out,
        rels: vec![1],
        level: 0,
    }
}

fn select(targets: Vec<BoundExpr>, group: Vec<usize>, having: Option<BoundExpr>) -> BoundSelect {
    BoundSelect {
        range_table: Vec::new(),
        from: Vec::new(),
        where_: None,
        target_list: targets
            .into_iter()
            .enumerate()
            .map(|(i, e)| TargetEntry { expr: e, name: format!("c{i}"), junk: false, origin: None })
            .collect(),
        group_by: GroupBy { exprs: group, ..GroupBy::default() },
        having,
        distinct: DistinctSpec::None,
        windows: Vec::new(),
        has_aggs: true,
        has_windows: false,
        has_target_srfs: false,
        has_sublinks: false,
    }
}

#[test]
fn grouping_sets_reject_mixed_sort_only_and_hash_only_keys() -> Result<()> {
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
    st.enter_level(names());

    for bit_oid in [oids::BIT, oids::VARBIT] {
        let mut sel = select(
            vec![
                BoundExpr::column(0, 1, 1, TypeId::of(bit_oid)),
                BoundExpr::column(0, 1, 2, TypeId::of(oids::XID)),
                agg("count", Vec::new(), true),
            ],
            vec![0, 1],
            None,
        );
        sel.group_by.sets = Some(vec![vec![0, 1], vec![0], vec![]]);
        let err = build_aggregate(&mut st, input_plan(), &sel, Vec::new())
            .err()
            .expect("mixed rollup must fail");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "could not implement GROUP BY");
        assert_eq!(
            err.detail.as_deref(),
            Some("Some of the datatypes only support hashing, while others only support sorting.")
        );

        sel.group_by.sets = Some(vec![vec![0], vec![1], vec![]]);
        build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
    }
    Ok(())
}

#[test]
fn identical_aggregates_collapse() -> Result<()> {
    let c1 = agg("count", Vec::new(), true);
    let c2 = agg("count", Vec::new(), true);
    let s = agg("sum", vec![col(3)], false);
    let got = collect_aggrefs(&[&c1, &c2, &s])?;
    assert_eq!(got.len(), 2);
    assert_eq!(got[0], c1);
    assert_eq!(got[1], s);
    Ok(())
}

#[test]
fn having_on_group_column_moves_below() -> Result<()> {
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
    st.enter_level(names());

    // SELECT b, sum(c) FROM t GROUP BY b HAVING NOT sum(c) AND NOT b
    let having = BoundExpr::and_all(vec![
        BoundExpr::not(agg("sum", vec![col(3)], false)),
        BoundExpr::not(col(2)),
    ]);
    let sel = select(vec![col(2), agg("sum", vec![col(3)], false)], vec![0], Some(having));
    let plan = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;

    assert_eq!(plan.vars.len(), 2);
    assert_eq!(plan.out[0].name, "b");
    assert_eq!(plan.out[1].name, "sum");
    match &plan.node {
        LogicalNode::Aggregate(a) => {
            assert_eq!(a.group_exprs.len(), 1);
            assert_eq!(a.aggrefs.len(), 1);
            assert_eq!(a.having.len(), 1);
            assert!(matches!(a.input.node, LogicalNode::Filter(_)));
        }
        other => panic!("expected aggregate node, got {other:?}"),
    }
    Ok(())
}

#[test]
fn duplicate_count_star_is_one_aggregate() -> Result<()> {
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
    st.enter_level(names());

    let sel = select(vec![agg("count", Vec::new(), true), agg("count", Vec::new(), true)], Vec::new(), None);
    let plan = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
    match &plan.node {
        LogicalNode::Aggregate(a) => {
            assert!(a.group_exprs.is_empty());
            assert_eq!(a.aggrefs.len(), 1);
            assert!(a.having.is_empty());
        }
        other => panic!("expected aggregate node, got {other:?}"),
    }
    assert_eq!(plan.vars.len(), 1);
    Ok(())
}

#[test]
fn having_aggregate_stays_above() -> Result<()> {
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
    st.enter_level(names());

    // SELECT b FROM t GROUP BY b HAVING NOT sum(c): the aggregate conjunct is not pushed down.
    let sel = select(vec![col(2)], vec![0], Some(BoundExpr::not(agg("sum", vec![col(3)], false))));
    let plan = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
    match &plan.node {
        LogicalNode::Aggregate(a) => {
            assert!(matches!(a.input.node, LogicalNode::Scan(_)));
            assert_eq!(a.having.len(), 1);
            assert_eq!(a.aggrefs.len(), 1);
        }
        other => panic!("expected aggregate node, got {other:?}"),
    }
    Ok(())
}

#[test]
fn plain_count_star_physical() -> Result<()> {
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
    st.enter_level(names());
    let sel = select(vec![agg("count", Vec::new(), true)], Vec::new(), None);
    let logical = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
    let node = crate::planner::plan_logical(&mut st, &logical)?;
    match &node.kind {
        NodeKind::Aggregate(a) => {
            assert_eq!(a.strategy, AggStrategy::Plain);
            assert_eq!(a.aggs.len(), 1);
            assert!(a.group_keys.is_empty());
        }
        other => panic!("expected Aggregate node, got {other:?}"),
    }
    Ok(())
}

#[test]
fn grouped_input_hashes_without_order() -> Result<()> {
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
    st.enter_level(names());
    let sel = select(vec![col(2), agg("sum", vec![col(3)], false)], vec![0], None);
    let logical = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
    let node = crate::planner::plan_logical(&mut st, &logical)?;
    match &node.kind {
        NodeKind::Aggregate(a) => assert_eq!(a.strategy, AggStrategy::Hashed),
        other => panic!("expected Aggregate node, got {other:?}"),
    }
    Ok(())
}

#[test]
fn supports_partial_agg_disables_array_agg_of_record() {
    let record_col = BoundExpr::column(0, 1, 0, TypeId::of(oids::RECORD));
    let int_col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let make_agg = |agg_oid: u32, name: &str, arg: BoundExpr| LogicalAggregate {
        input: input_plan(),
        group_exprs: Vec::new(),
        grouping_sets: None,
        aggrefs: vec![BoundExpr::new(
            ExprKind::Aggref(Box::new(Aggref {
                agg: agg_oid,
                name: name.to_string(),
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
            TypeId::of(oids::RECORD_ARRAY),
        )],
        having: Vec::new(),
    };
    assert!(!supports_partial_agg(&make_agg(2335, "array_agg", record_col.clone())));
    assert!(supports_partial_agg(&make_agg(2335, "array_agg", int_col)));
    assert!(supports_partial_agg(&make_agg(2147, "count", record_col)));
}

#[test]
fn degenerate_grouping_folds_to_result_or_append_of_results() -> Result<()> {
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
    st.enter_level(names());

    // `SELECT 1 FROM t GROUP BY ()` -> bare `Result` discarding `t`.
    let mut single = select(vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)], Vec::new(), None);
    single.has_aggs = false;
    single.group_by.sets = Some(vec![vec![]]);
    let lp_single = build_aggregate(&mut st, input_plan(), &single, Vec::new())?;
    let built_single = crate::planner::plan_logical(&mut st, &lp_single)?;
    let NodeKind::Result(res) = &built_single.kind else {
        panic!("expected Result for GROUP BY (), got {:?}", built_single.kind);
    };
    assert!(res.one_time_filter.is_none());
    assert_eq!(res.exprs.len(), 1);

    // `SELECT 1 FROM t GROUP BY (), ()` -> `Append` of two `Result`s.
    let mut multi = single.clone();
    multi.group_by.sets = Some(vec![vec![], vec![]]);
    let lp_multi = build_aggregate(&mut st, input_plan(), &multi, Vec::new())?;
    let built_multi = crate::planner::plan_logical(&mut st, &lp_multi)?;
    let NodeKind::Append(app) = &built_multi.kind else {
        panic!("expected Append for GROUP BY (), (), got {:?}", built_multi.kind);
    };
    assert_eq!(app.children.len(), 2);
    assert!(app.children.iter().all(|c| matches!(c.kind, NodeKind::Result(_))));

    // `HAVING false` propagates as `one_time_filter`.
    let mut with_having = single;
    with_having.having = Some(BoundExpr::bool_const(false));
    let lp_having = build_aggregate(&mut st, input_plan(), &with_having, Vec::new())?;
    let built_having = crate::planner::plan_logical(&mut st, &lp_having)?;
    let NodeKind::Result(res_h) = &built_having.kind else {
        panic!("expected Result for GROUP BY () HAVING false, got {:?}", built_having.kind);
    };
    assert!(res_h.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const));
    Ok(())
}

#[test]
fn wave13_13c_groupingsets_2343_keeps_initplan_1_and_3() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let sql = "explain (costs off) select (select grouping(v1)) from (values ((select 1))) v(v1) group by cube(v1)";
    let raw = pgarbor_sql::parse_one(sql)?;
    let bctx = pgarbor_sql::BindContext {
        env: &env,
        session: pgarbor_sql::BindSession { database: "postgres".into() },
        io_config: pgarbor_types::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bound = pgarbor_sql::bind(&raw, &bctx)?;
    let inner = match bound.statement {
        pgarbor_sql::ir::BoundStatement::Explain(e) => *e.statement,
        other => panic!("expected Explain, got {other:?}"),
    };
    let opts = PlanOptions { for_explain: true, ..PlanOptions::default() };
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: opts,
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let plan = crate::plan(&inner, &ctx)?;
    let rendered = crate::explain_fmt::render(&plan, &pgarbor_sql::ir::ExplainOptions {
        costs: false,
        ..Default::default()
    }, &crate::explain_fmt::ExplainSession::default())?.join("\n");
    let expected = [
        "MixedAggregate",
        "  Hash Key: (InitPlan 3).col1",
        "  Group Key: ()",
        "  InitPlan 1",
        "    ->  Result",
        "  InitPlan 3",
        "    ->  Result",
        "  ->  Result",
        "  SubPlan 2",
        "    ->  Result",
    ]
    .join("\n");
    assert_eq!(rendered, expected, "subplans={:#?}", plan.subplans);
    Ok(())
}
