use super::planner_agg::{can_partial_agg, gather_grouping_paths};
use super::planner_distinct::{asc_distinct_key, create_partial_distinct_paths, PartialDistinctArgs};
use crate::logical::LogicalAggregate;
use crate::plan::{AggStrategy, DistinctStrategy, LimitNode, PlanNode};

use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalLockRows, LogicalScan, ScanSource};
use crate::plan::OutCol;
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{Aggref, FuncCallExpr, OpExpr, OpRef};
use pgarbor_types::catalog_data::{AggKind, Volatility};
use pgarbor_types::TypeId;

fn ctx<'a>(env: &'a pgarbor_catalog::CatalogEnv, options: PlanOptions) -> PlanContext<'a> {
    PlanContext {
        env,
        param_types: Vec::new(),
        param_values: None,
        options,
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    }
}

fn col(attnum: i16) -> BoundExpr {
    BoundExpr::column(0, 1, attnum, TypeId::INT4)
}

fn agg_expr(agg: u32, name: &str, args: Vec<BoundExpr>, distinct: bool, star: bool) -> BoundExpr {
    BoundExpr::new(
        ExprKind::Aggref(Box::new(Aggref {
            agg,
            name: name.to_string(),
            args,
            direct_args: Vec::new(),
            kind: AggKind::Normal,
            distinct,
            filter: None,
            order_by: Vec::new(),
            star,
            variadic: false,
            levels_up: 0,
        })),
        TypeId::INT8,
    )
}

fn dummy_scan() -> LogicalPlan {
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::Values { rows: Vec::new() },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: vec![col(1)],
        out: vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }],
        rels: vec![1],
        level: 0,
    }
}

#[test]
fn make_sort_input_target_postpones_volatile_agg_wrapper() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let c = ctx(&env, PlanOptions::default());
    let st = PlannerState::new(&c);

    // Mirrors sqljson tail: SELECT i % 2, JSON_ARRAYAGG(i) || random()::text ORDER BY count(*).
    let group_col = col(1);
    let json_agg = agg_expr(2803, "json_agg_strict", vec![col(1)], false, false);
    let random_call = BoundExpr::new(
        ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: 1598,
            name: "random".to_string(),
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
            input_collation: 0,
            packed_arg: false,
            identity_next: false,
            written_args: None,
        })),
        TypeId::FLOAT8,
    );
    let wrapped = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: OpRef {
                op: 654,
                proc: 1258,
                name: "||".to_string(),
                volatility: Volatility::Immutable,
                strict: false,
                collation: 0,
            },
            args: vec![json_agg.clone(), random_call],
        })),
        TypeId::TEXT,
    );
    let count_star = agg_expr(2803, "count", Vec::new(), false, true);

    let target = [group_col.clone(), wrapped, count_star.clone()];
    let sortgrouprefs = [true, false, true];
    let res = make_sort_input_target(&st, &target, &sortgrouprefs, false, false, 0.0);
    assert!(res.needs_post_sort_projection);
    assert!(!res.have_postponed_srfs);
    assert_eq!(res.exprs, vec![group_col, count_star, json_agg]);
    Ok(())
}

#[test]
fn parallel_mode_ok_respects_workers_and_hazards() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 0;
    let c = ctx(&env, opts);
    let mut st = PlannerState::new(&c);
    init_parallel_mode_ok(&mut st, &dummy_scan());
    assert!(!st.parallel_mode_ok);

    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    let c = ctx(&env, opts);
    let mut st = PlannerState::new(&c);
    init_parallel_mode_ok(&mut st, &dummy_scan());
    assert!(st.parallel_mode_ok);

    let mut st = PlannerState::new(&c);
    let locked = LogicalPlan {
        node: LogicalNode::LockRows(Box::new(LogicalLockRows {
            input: dummy_scan(),
            tables: Vec::new(),
            barrier: false,
        })),
        ..dummy_scan()
    };
    init_parallel_mode_ok(&mut st, &locked);
    assert!(!st.parallel_mode_ok);
    Ok(())
}

#[test]
fn can_partial_agg_and_degenerate_grouping_checks() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    let c = ctx(&env, opts);
    let mut st = PlannerState::new(&c);
    st.parallel_mode_ok = true;

    let ok_agg = LogicalAggregate {
        input: dummy_scan(),
        group_exprs: vec![col(1)],
        grouping_sets: None,
        aggrefs: vec![agg_expr(2803, "count", Vec::new(), false, true)],
        having: Vec::new(),
    };
    assert!(can_partial_agg(&st, &ok_agg));
    assert!(!is_degenerate_grouping(&ok_agg));

    let distinct_agg = LogicalAggregate {
        aggrefs: vec![agg_expr(2147, "count", vec![col(1)], true, false)],
        ..ok_agg.clone()
    };
    assert!(!can_partial_agg(&st, &distinct_agg));

    let degen = LogicalAggregate {
        input: dummy_scan(),
        group_exprs: Vec::new(),
        grouping_sets: None,
        aggrefs: Vec::new(),
        having: vec![BoundExpr::bool_const(true)],
    };
    assert!(!can_partial_agg(&st, &degen));
    assert!(is_degenerate_grouping(&degen));
    Ok(())
}

#[test]
fn apply_target_to_rel_respects_parallel_safety() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    opts.parallel.setup_cost = 0.0;
    opts.parallel.tuple_cost = 0.0;
    let c = ctx(&env, opts);
    let st = PlannerState::new(&c);

    let serial = Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 1000.0, 8.0, |_| {
        Err(pgarbor_common::PgError::internal("unused"))
    });
    let partial = Path {
        safe: true,
        workers: 2,
        ..Path::new(&st, Cost { startup: 0.0, total: 40.0 }, 400.0, 8.0, |_| {
            Err(pgarbor_common::PgError::internal("unused"))
        })
    };

    // Parallel-safe target projects partial paths and generates Gather.
    let mut rel = Rel::new(false, Rc::default());
    rel.consider_parallel = true;
    rel.add(serial.clone());
    rel.add_partial(partial.clone());
    apply_target_to_rel(&st, &mut rel, true, |p| Path {
        cost: Cost { startup: p.cost.startup, total: p.cost.total + 1.0 },
        ..p.clone()
    })?;
    assert!(!rel.partial.is_empty());
    assert!(rel.consider_parallel);
    assert!((rel.cheapest()?.cost.total - 41.0).abs() < 1e-9);

    // Non-parallel-safe target emits Gather BEFORE clearing partial paths.
    let mut rel = Rel::new(false, Rc::default());
    rel.consider_parallel = true;
    rel.add(serial);
    rel.add_partial(partial);
    apply_target_to_rel(&st, &mut rel, false, |p| Path {
        cost: Cost { startup: p.cost.startup, total: p.cost.total + 1.0 },
        ..p.clone()
    })?;
    assert!(rel.partial.is_empty());
    assert!(!rel.consider_parallel);
    assert!((rel.cheapest()?.cost.total - 41.0).abs() < 1e-9);
    Ok(())
}

#[test]
fn gather_grouping_paths_emits_gather_merge_sort_for_partial_hashagg() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    opts.parallel.setup_cost = 10.0;
    opts.parallel.tuple_cost = 0.1;
    let c = ctx(&env, opts);
    let st = PlannerState::new(&c);

    let raw_input = Path {
        safe: true,
        workers: 2,
        ..Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 5000.0, 8.0, |_| {
            Err(pgarbor_common::PgError::internal("unused"))
        })
    };
    let partial_est = Estimate { startup_cost: 120.0, total_cost: 120.5, rows: 15.0, width: 16 };
    let key = SortKeySpec { expr: col(1), descending: false, nulls_first: false, collation: 0, using_op: None };
    let choices = gather_grouping_paths(&st, vec![(raw_input, AggStrategy::Hashed, partial_est, 0, vec![key], false)]);
    assert_eq!(choices.len(), 2);
    assert!(!choices[0].is_merge);
    assert!(choices[1].is_merge);
    assert_eq!(choices[1].partial_strategy, AggStrategy::Hashed);
    assert_eq!(choices[1].merge_order.len(), 1);
    assert!(choices[1].gather_est.total_cost > choices[0].gather_est.total_cost);
    Ok(())
}

#[test]
fn create_partial_distinct_paths_builds_parallel_and_respects_gates() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    opts.parallel.setup_cost = 10.0;
    opts.parallel.tuple_cost = 0.01;
    let c = ctx(&env, opts);
    let mut st = PlannerState::new(&c);
    st.parallel_mode_ok = true;

    let source = dummy_scan();
    let col1 = col(1);
    let key = asc_distinct_key(col1.clone());
    let partial = Path {
        safe: true,
        workers: 2,
        ..Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 5000.0, 8.0, |st| {
            let mut n = st.new_node(
                NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)),
                vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
            );
            n.vars = vec![col(1)];
            Ok(n)
        })
    };
    let mut input = Rel::new(false, Rc::default());
    input.consider_parallel = true;
    input.add(Path { safe: false, workers: 0, cost: Cost { startup: 0.0, total: 500.0 }, rows: 10000.0, ..partial.clone() });
    input.add_partial(partial);

    // Plain DISTINCT produces parallel plans with Gather / Gather Merge -> Distinct.
    let built_rel = create_partial_distinct_paths(
        &st,
        &source,
        &input,
        PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: true, sorts: true },
    )?
        .expect("expected parallel distinct rel");
    assert!(!built_rel.paths.is_empty());
    let best = built_rel.cheapest()?;
    let node = best.build(&mut st)?;
    let NodeKind::Distinct(top) = &node.kind else { panic!("expected final Distinct, got {:?}", node.kind) };
    let below_top = match &top.input.kind {
        NodeKind::Sort(s) => &s.input.kind,
        other => other,
    };
    let NodeKind::Gather(g) = below_top else { panic!("expected Gather (or Sort -> Gather) below final Distinct, got {:?}", top.input.kind) };
    assert_eq!(g.workers, 2);
    let has_partial_distinct = match &g.input.kind {
        NodeKind::Distinct(_) => true,
        NodeKind::Sort(s) => matches!(s.input.kind, NodeKind::Distinct(_)),
        _ => false,
    };
    assert!(has_partial_distinct, "expected partial Distinct inside Gather, got {:?}", g.input.kind);

    // DISTINCT ON is rejected.
    assert!(create_partial_distinct_paths(
        &st,
        &source,
        &input,
        PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: true, hashes: true, sorts: true },
    )?.is_none());

    // Non-parallel-safe / volatile function (random(), OID 1598) is rejected.
    let volatile_expr = BoundExpr::new(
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
            input_collation: 0,
            packed_arg: false,
            identity_next: false,
            written_args: None,
        })),
        TypeId::FLOAT8,
    );
    assert!(create_partial_distinct_paths(
        &st,
        &source,
        &input,
        PartialDistinctArgs { exprs: &[volatile_expr], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: true, sorts: true },
    )?.is_none());

    // enable_hashagg = false disables hashed partial distinct (only sorted remains).
    let mut opts_no_hash = c.options.clone();
    opts_no_hash.enable_hashagg = false;
    let c_no_hash = ctx(&env, opts_no_hash);
    let mut st_no_hash = PlannerState::new(&c_no_hash);
    st_no_hash.parallel_mode_ok = true;
    let sorted_only = create_partial_distinct_paths(
        &st_no_hash,
        &source,
        &input,
        PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: true, sorts: true },
    )?
        .expect("expected sorted parallel distinct rel");
    let node = sorted_only.cheapest()?.build(&mut st_no_hash)?;
    let NodeKind::Distinct(top) = &node.kind else { panic!("expected final Distinct") };
    assert_eq!(top.strategy, DistinctStrategy::Sorted);
    let NodeKind::Gather(g) = &top.input.kind else { panic!("expected Gather Merge") };
    assert!(!g.merge.is_empty());

    // C-P1-5: When path.order is non-empty and enable_gathermerge = false, unordered Gather
    // is also emitted so final Distinct can use hashing without a disabled Gather Merge.
    let mut opts_no_gm = c.options.clone();
    opts_no_gm.parallel.gathermerge = false;
    let c_no_gm = ctx(&env, opts_no_gm);
    let mut st_no_gm = PlannerState::new(&c_no_gm);
    st_no_gm.parallel_mode_ok = true;
    let mut ordered_input = Rel::new(false, Rc::default());
    ordered_input.consider_parallel = true;
    ordered_input.add(Path {
        safe: false,
        workers: 0,
        cost: Cost { startup: 0.0, total: 5000.0 },
        rows: 10000.0,
        order: vec![key.clone()],
        ..input.partial[0].as_ref().clone()
    });
    ordered_input.add_partial(Path {
        order: vec![key.clone()],
        ..input.partial[0].as_ref().clone()
    });
    let no_gm_rel = create_partial_distinct_paths(
        &st_no_gm,
        &source,
        &ordered_input,
        PartialDistinctArgs { exprs: &[col1.clone()], keys: &[key.clone()], groups: 50.0, key_slots: &[0], collations: &[0], on: false, hashes: false, sorts: true },
    )?
        .expect("expected parallel distinct rel with enable_gathermerge=off");
    let best_no_gm = no_gm_rel.cheapest()?;
    assert_eq!(best_no_gm.disabled, 0);
    let built_no_gm = best_no_gm.build(&mut st_no_gm)?;
    let NodeKind::Distinct(top_no_gm) = &built_no_gm.kind else { panic!("expected final Distinct") };
    let below_no_gm = match &top_no_gm.input.kind {
        NodeKind::Sort(s) => &s.input.kind,
        other => other,
    };
    let NodeKind::Gather(g_no_gm) = below_no_gm else { panic!("expected unordered Gather, got {:?}", top_no_gm.input.kind) };
    assert!(g_no_gm.merge.is_empty());
    assert!(matches!(&g_no_gm.input.kind, NodeKind::Distinct(d) if d.strategy == DistinctStrategy::Sorted));

    // C-P2-3: Constant-keyed DISTINCT (keys empty, exprs non-empty) produces parallel Limit 1
    // even when sorts == false.
    let const_expr = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
    let const_rel = create_partial_distinct_paths(
        &st,
        &source,
        &input,
        PartialDistinctArgs { exprs: &[const_expr], keys: &[], groups: 1.0, key_slots: &[0], collations: &[0], on: false, hashes: false, sorts: false },
    )?
        .expect("expected parallel constant-keyed distinct rel when sorts=false");
    let const_node = const_rel.cheapest()?.build(&mut st)?;
    let NodeKind::Limit(outer_lim) = &const_node.kind else { panic!("expected outer Limit 1, got {:?}", const_node.kind) };
    let NodeKind::Gather(const_g) = &outer_lim.input.kind else { panic!("expected Gather, got {:?}", outer_lim.input.kind) };
    assert!(matches!(const_g.input.kind, NodeKind::Limit(_)));
    Ok(())
}

#[test]
fn create_ordered_paths_uses_unordered_gather_when_gathermerge_off() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 2;
    opts.parallel.setup_cost = 10.0;
    opts.parallel.tuple_cost = 0.01;
    opts.parallel.gathermerge = false;
    let c = ctx(&env, opts);
    let mut st = PlannerState::new(&c);
    st.parallel_mode_ok = true;

    let source = dummy_scan();
    let key = asc_distinct_key(col(1));
    let partial = Path {
        safe: true,
        workers: 2,
        ..Path::new(&st, Cost { startup: 0.0, total: 100.0 }, 5000.0, 8.0, |st| {
            let mut n = st.new_node(
                NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)),
                vec![crate::plan::OutCol { name: "a".into(), ty: TypeId::INT4 }],
            );
            n.vars = vec![col(1)];
            Ok(n)
        })
    };
    let mut input = Rel::new(false, Rc::default());
    input.consider_parallel = true;
    input.add(Path { safe: false, workers: 0, cost: Cost { startup: 0.0, total: 5000.0 }, rows: 10000.0, ..partial.clone() });
    input.add_partial(partial);

    let ordered = create_ordered_paths(&st, &source, &input, &[key], None)?;
    let best = ordered.cheapest()?;
    assert_eq!(best.disabled, 0);
    assert_eq!(best.rows, 10000.0);
    let node = best.build(&mut st)?;
    let NodeKind::Sort(s) = &node.kind else { panic!("expected Sort -> Gather, got {:?}", node.kind) };
    let NodeKind::Gather(g) = &s.input.kind else { panic!("expected unordered Gather under Sort, got {:?}", s.input.kind) };
    assert!(g.merge.is_empty());
    assert_eq!(s.input.est.rows, 10000.0);
    Ok(())
}

fn dummy_seq_scan_node(st: &mut PlannerState) -> PlanNode {
    st.new_node(
        NodeKind::SeqScan(crate::plan::SeqScan {
            table: crate::plan::TableRef {
                oid: 1,
                schema: "public".into(),
                name: "t".into(),
                alias: "t".into(),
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
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
    )
}

#[test]
fn driving_scans_descends_into_limit() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let c = ctx(&env, PlanOptions::default());
    let mut st = PlannerState::new(&c);
    let scan = dummy_seq_scan_node(&mut st);
    let limit = st.new_node(
        NodeKind::Limit(Box::new(LimitNode {
            input: scan,
            count: Some(BoundExpr::constant(Datum::Int8(5), TypeId::INT8)),
            offset: None,
            with_ties: false,
            ties_keys: Vec::new(),
        })),
        vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
    );
    let mut scans = Vec::new();
    limit.driving_scans(&mut scans);
    assert_eq!(scans.len(), 1);
    assert!(matches!(scans[0].kind, NodeKind::SeqScan(_)));
    Ok(())
}

#[test]
fn create_limit_path_wraps_gather_merge_without_inner_limit() -> Result<()> {
    // PG 18.7 select_parallel.out:499 / planner.c:2141:
    // Limit -> Gather Merge -> Sort -> Parallel Seq Scan (no inner Limit below Gather Merge).
    let (_kv, env) = testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 1;
    opts.parallel.setup_cost = 0.0;
    opts.parallel.tuple_cost = 0.01;
    let c = ctx(&env, opts);
    let mut st = PlannerState::new(&c);
    st.parallel_mode_ok = true;

    let count_expr = BoundExpr::constant(Datum::Int8(1000), TypeId::INT8);
    let key = asc_distinct_key(col(1));
    let sort_lp = LogicalPlan {
        node: LogicalNode::Sort(Box::new(crate::logical::LogicalSort {
            input: dummy_scan(),
            keys: vec![key.clone()],
        })),
        vars: vec![col(1)],
        out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        rels: vec![1],
        level: 0,
    };
    let limit = LogicalLimit {
        input: sort_lp,
        count: Some(count_expr.clone()),
        offset: None,
        with_ties: false,
        ties_keys: Vec::new(),
    };
    let rel = create_limit_path(&mut st, &limit, Goal { order_by: vec![key], ..Goal::default() })?;
    let best = rel.cheapest()?;
    let node = best.build(&mut st)?;
    let NodeKind::Limit(outer) = &node.kind else {
        panic!("expected outer Limit, got {:?}", node.kind);
    };
    assert_eq!(outer.count.as_ref().and_then(BoundExpr::as_const), Some(&Datum::Int8(1000)));
    if let NodeKind::Gather(g) = &outer.input.kind {
        assert!(
            !matches!(g.input.kind, NodeKind::Limit(_)),
            "must not inject partial Limit beneath Gather/Gather Merge"
        );
    }
    Ok(())
}
