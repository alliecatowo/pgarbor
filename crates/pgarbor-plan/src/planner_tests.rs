use pgarbor_catalog::testing;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::{bind, parse_one, BindContext, BindOutput, BindSession};
use pgarbor_types::{IoConfig, TypeId};

use crate::context::{PlanContext, PlanOptions};
use crate::plan::{CteBodyPlan, NodeKind, PlanKind};

fn bind_sql(env: &CatalogEnv, sql: &str) -> Result<BindOutput> {
    let raw = parse_one(sql)?;
    let bind_ctx = BindContext {
        env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    bind(&raw, &bind_ctx)
}

fn plan_ctx(env: &CatalogEnv) -> PlanContext<'_> {
    PlanContext {
        env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    }
}

#[test]
fn select_one_plans_result_node() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let bound = bind_sql(&env, "select 1")?;
    let plan = crate::plan(&bound.statement, &plan_ctx(&env))?;
    assert_eq!(plan.kind, PlanKind::Select);
    assert!(matches!(plan.root.kind, NodeKind::Result(_)));
    assert_eq!(plan.output.len(), 1);
    assert_eq!(plan.output[0].name, "?column?");
    assert_eq!(plan.output[0].type_id, TypeId::INT4);
    assert_eq!(plan.output[0].column_attnum, 0);
    assert_eq!(plan.catalog_version, env.snapshot().version());
    Ok(())
}

#[test]
fn utility_statement_is_not_plannable() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let err = crate::plan(&BoundStatement::Empty, &plan_ctx(&env))
        .err()
        .ok_or_else(|| PgError::internal("expected a planning error"))?;
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(err.message, "statement is not plannable");
    Ok(())
}

#[test]
fn filter_order_limit_plans_over_a_table() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ddl = bind_sql(&env, "create table t (a int4)")?;
    let spec = match ddl.statement {
        BoundStatement::CreateTable(spec) => spec,
        _ => return Err(PgError::internal("expected CREATE TABLE")),
    };
    let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
    let bound = bind_sql(&env, "select a from t where a > 1 order by a limit 3")?;
    let plan = crate::plan(&bound.statement, &plan_ctx(&env))?;
    assert_eq!(plan.kind, PlanKind::Select);
    assert_eq!(plan.output.len(), 1);
    assert_eq!(plan.output[0].name, "a");
    assert_eq!(plan.output[0].column_attnum, 1);
    assert!(!plan.deps.relations.is_empty());
    Ok(())
}

#[test]
fn filter_node_merges_nested_one_time_gates() -> Result<()> {
    use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = plan_ctx(&env);
    let mut st = crate::context::PlannerState::new(&ctx);
    let inner = BoundExpr::new(ExprKind::Param(0), TypeId::BOOL);
    let outer = BoundExpr::new(ExprKind::Param(1), TypeId::BOOL);
    let result = st.new_node(
        super::NodeKind::Result(super::ResultNode {
            exprs: vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)],
            one_time_filter: Some(inner),
            unscanned: Vec::new(),
        }),
        vec![crate::plan::OutCol { name: "a".to_string(), ty: TypeId::INT4 }],
    );
    let merged = super::planner_filter::filter_node(&mut st, result, &[outer], 0)?;
    let super::NodeKind::Result(r) = &merged.kind else {
        panic!("expected single merged Result, got {:?}", merged.kind);
    };
    let Some(ExprKind::Bool(b)) = r.one_time_filter.as_ref().map(|e| &e.kind) else {
        panic!("expected merged AND one_time_filter, got {:?}", r.one_time_filter);
    };
    assert_eq!(b.op, BoolOp::And);
    assert_eq!(b.args.len(), 2);
    Ok(())
}

#[test]
fn cte_scan_propagates_body_ordering_only_when_requested() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut cur_env = env;
    for sql in [
        "create table tenk_like (unique1 int4)",
        "create index tenk_like_unique1 on tenk_like (unique1)",
    ] {
        let bound = bind_sql(&cur_env, sql)?;
        let (_res, next) = testing::run(&mut kv, &cur_env, |t| match &bound.statement {
            BoundStatement::CreateTable(spec) => t.create_table(spec).map(|_| ()),
            BoundStatement::CreateIndex(spec) => t.create_index(spec).map(|_| ()),
            _ => Ok(()),
        })?;
        cur_env = next;
    }
    let ctx = PlanContext {
        options: PlanOptions {
            for_explain: false,
            enable_hashjoin: false,
            enable_nestloop: false,
            enable_hashagg: false,
            ..PlanOptions::default()
        },
        ..plan_ctx(&cur_env)
    };
    let bound_ordered = bind_sql(
        &cur_env,
        "with x as materialized (select unique1 from tenk_like b order by unique1) select count(*) from tenk_like a where unique1 in (select * from x)",
    )?;
    let mut st_ord = crate::context::PlannerState::new(&ctx);
    let BoundStatement::Query(q_ord) = &bound_ordered.statement else {
        return Err(PgError::internal("expected query"));
    };
    let lp_ord = crate::build::build_query(&mut st_ord, q_ord)?;
    assert!(
        matches!(&st_ord.ctes[0].body, CteBodyPlan::Query(body) if !body.ordering.is_empty()),
        "ordered CTE body should retain ordering"
    );
    let cte_scan_ord = super::plan_scan(
        &mut st_ord,
        &crate::logical::LogicalPlan {
            node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 2,
                source: crate::logical::ScanSource::Cte { cte_id: 0 },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![pgarbor_sql::ir::BoundExpr::column(0, 2, 1, TypeId::INT4)],
            out: vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
            rels: vec![2],
            level: 0,
        },
        &crate::logical::LogicalScan {
            rt_index: 2,
            source: crate::logical::ScanSource::Cte { cte_id: 0 },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        },
    )?;
    assert_eq!(cte_scan_ord.ordering.len(), 1, "CTE Scan must inherit body ordering");
    assert!(matches!(&cte_scan_ord.ordering[0].expr.kind, pgarbor_sql::ir::ExprKind::Column(c) if c.rt_index == 2 && c.attnum == 1));
    let _ = lp_ord;

    let bound_plain = bind_sql(
        &cur_env,
        "with x as materialized (select unique1 from tenk_like b) select count(*) from tenk_like a where unique1 in (select * from x)",
    )?;
    let mut st_plain = crate::context::PlannerState::new(&ctx);
    let BoundStatement::Query(q_plain) = &bound_plain.statement else {
        return Err(PgError::internal("expected query"));
    };
    let _ = crate::build::build_query(&mut st_plain, q_plain)?;
    assert!(
        matches!(&st_plain.ctes[0].body, CteBodyPlan::Query(body) if body.ordering.is_empty()),
        "unordered plain SELECT CTE body should not expose incidental ordering"
    );
    Ok(())
}

#[test]
fn goes_into_refuses_lateral_mark_level_quals() -> Result<()> {
    use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef};
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = plan_ctx(&env);
    let mut st = crate::context::PlannerState::new(&ctx);
    let mut child_scan = crate::logical::LogicalPlan {
        node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 1,
            source: crate::logical::ScanSource::Values { rows: vec![vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)]] },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
        out: vec![crate::plan::OutCol { name: "two".to_string(), ty: TypeId::INT4 }],
        rels: vec![1],
        level: 1,
    };
    child_scan = crate::logical::LogicalPlan {
        node: crate::logical::LogicalNode::Project(Box::new(crate::logical::LogicalProject {
            input: child_scan,
            exprs: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
            n_visible: 1,
            has_srf: false,
        })),
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
        out: vec![crate::plan::OutCol { name: "two".to_string(), ty: TypeId::INT4 }],
        rels: vec![1],
        level: 1,
    };
    let gt = OpRef {
        op: 521,
        proc: 147,
        name: ">".to_string(),
        volatility: pgarbor_types::catalog_data::Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    let outer_col = BoundExpr::column(crate::join::MARK_LEVEL, 1, 1, TypeId::INT4);
    let inner_col = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let lateral_qual = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: gt.clone(), args: vec![outer_col, inner_col.clone()] })), TypeId::BOOL);
    let local_qual = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr { op: gt, args: vec![inner_col, BoundExpr::constant(pgarbor_types::Datum::Int4(0), TypeId::INT4)] })),
        TypeId::BOOL,
    );
    assert!(!super::planner_scan::goes_into(&st, &lateral_qual, 2, &child_scan, None, false));
    assert!(super::planner_scan::goes_into(&st, &local_qual, 2, &child_scan, None, false));
    let mut quals = vec![lateral_qual.clone(), local_qual];
    let restricted = super::planner_scan::push_into_subquery(&mut st, (0, 2), &mut quals, &child_scan)?;
    assert!(restricted.is_some());
    assert_eq!(quals, vec![lateral_qual], "lateral join qual must stay on Subquery Scan");
    Ok(())
}

fn find_values_scan(node: &crate::plan::PlanNode) -> Option<&crate::plan::ValuesScan> {
    match &node.kind {
        NodeKind::ValuesScan(v) => Some(v),
        _ => node.children().into_iter().find_map(find_values_scan),
    }
}

fn bind_sql_with_params(env: &CatalogEnv, sql: &str, declared_params: Vec<TypeId>) -> Result<BindOutput> {
    let raw = parse_one(sql)?;
    let bind_ctx = BindContext {
        env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params,
        transform_null_equals: false,
    };
    bind(&raw, &bind_ctx)
}

fn plan_ctx_with_params(env: &CatalogEnv, param_types: Vec<TypeId>) -> PlanContext<'_> {
    PlanContext {
        env,
        param_types,
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    }
}

#[test]
fn values_scan_all_const_classification_and_explain_parity() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ddl = bind_sql(&env, "create table b_bulk (id int4, val text)")?;
    let spec = match ddl.statement {
        BoundStatement::CreateTable(spec) => spec,
        _ => return Err(PgError::internal("expected CREATE TABLE")),
    };
    let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;

    // Backward compatibility: ValuesScan::new defaults all_const to false.
    let compat = crate::plan::ValuesScan::new(Vec::new(), None);
    assert!(!compat.all_const);

    // Pure constant INSERT ... VALUES -> all_const = true.
    let bound_const = bind_sql(&env, "insert into b_bulk (id, val) values (1, 'a'), (2, 'b')")?;
    let plan_const = crate::plan(&bound_const.statement, &plan_ctx(&env))?;
    let vs_const = find_values_scan(&plan_const.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(vs_const.all_const, "pure constant INSERT VALUES must set all_const = true");

    // Constant-foldable expression (1 + 2) -> folds to Const -> all_const = true.
    let bound_fold = bind_sql(&env, "insert into b_bulk (id, val) values (1 + 2, 'a'), (4, 'b')")?;
    let plan_fold = crate::plan(&bound_fold.statement, &plan_ctx(&env))?;
    let vs_fold = find_values_scan(&plan_fold.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(vs_fold.all_const, "constant-folded INSERT VALUES must set all_const = true");

    // Volatile call -> all_const = false.
    let bound_vol = bind_sql(&env, "insert into b_bulk (id, val) values (1, 'a'), (2, random()::text)")?;
    let plan_vol = crate::plan(&bound_vol.statement, &plan_ctx(&env))?;
    let vs_vol = find_values_scan(&plan_vol.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(!vs_vol.all_const, "volatile call must set all_const = false");

    // Param -> all_const = false.
    let bound_param = bind_sql_with_params(&env, "insert into b_bulk (id, val) values ($1, 'a'), (2, 'b')", vec![TypeId::INT4])?;
    let plan_param = crate::plan(&bound_param.statement, &plan_ctx_with_params(&env, vec![TypeId::INT4]))?;
    let vs_param = find_values_scan(&plan_param.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(!vs_param.all_const, "Param must set all_const = false");

    // SubPlan -> all_const = false.
    let bound_sub = bind_sql(&env, "insert into b_bulk (id, val) values ((select 1), 'a'), (2, 'b')")?;
    let plan_sub = crate::plan(&bound_sub.statement, &plan_ctx(&env))?;
    let vs_sub = find_values_scan(&plan_sub.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(!vs_sub.all_const, "SubPlan must set all_const = false");

    // regclass constant -> all_const = false and records relation dependency.
    let ddl_reg = bind_sql(&env, "create table reg_t (r regclass)")?;
    let spec_reg = match ddl_reg.statement {
        BoundStatement::CreateTable(spec) => spec,
        _ => return Err(PgError::internal("expected CREATE TABLE")),
    };
    let (_res_reg, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec_reg).map(|_| ()))?;
    let b_bulk_oid = match &bound_const.statement {
        BoundStatement::Insert(ins) => ins.target.oid,
        _ => return Err(PgError::internal("expected INSERT")),
    };
    let bound_reg = bind_sql(&env, "insert into reg_t (r) values ('reg_t'::regclass), ('b_bulk'::regclass)")?;
    let plan_reg = crate::plan(&bound_reg.statement, &plan_ctx(&env))?;
    let vs_reg = find_values_scan(&plan_reg.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(!vs_reg.all_const, "regclass constants must set all_const = false so deps are recorded");
    assert!(plan_reg.deps.relations.contains(&b_bulk_oid), "regclass constant must record referenced relation dep");

    // SELECT FROM VALUES: pure const with WHERE filter keeps all_const = true and finalizes filter.
    let bound_sel_const = bind_sql(&env, "select id, val from (values (1, 'a'), (2, 'b')) as v(id, val) where id > 1")?;
    let plan_sel_const = crate::plan(&bound_sel_const.statement, &plan_ctx(&env))?;
    let vs_sel_const = find_values_scan(&plan_sel_const.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(vs_sel_const.all_const);
    assert!(vs_sel_const.filter.is_some(), "VALUES filter must still be preserved");

    // SELECT FROM VALUES: correlated Var -> all_const = false.
    let bound_var = bind_sql(&env, "select b.id from b_bulk b join lateral (select x from (values (b.id), (2)) as v(x)) s on true")?;
    let plan_var = crate::plan(&bound_var.statement, &plan_ctx(&env))?;
    let vs_var = find_values_scan(&plan_var.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(!vs_var.all_const, "correlated Var in VALUES must set all_const = false");

    // SELECT FROM VALUES: non-const expression / Param / SubPlan -> all_const = false.
    let bound_expr = bind_sql(&env, "select x from (values (1), (random()::int4)) as v(x)")?;
    let plan_expr = crate::plan(&bound_expr.statement, &plan_ctx(&env))?;
    let vs_expr = find_values_scan(&plan_expr.root)
        .ok_or_else(|| PgError::internal("expected ValuesScan"))?;
    assert!(!vs_expr.all_const);

    // EXPLAIN (VERBOSE, COSTS ON) matches identically with all_const = true vs all_const = false.
    let mut explain_ctx = plan_ctx(&env);
    explain_ctx.options.for_explain = true;
    let mut plan_fast = crate::plan(&bound_const.statement, &explain_ctx)?;
    let mut plan_slow = plan_fast.clone();
    if let NodeKind::ModifyTable(m) = &mut plan_slow.root.kind {
        if let NodeKind::ValuesScan(vs) = &mut m.input.kind {
            assert!(vs.all_const);
            vs.all_const = false;
        }
    }
    let explain_opts = pgarbor_sql::ir::ExplainOptions {
        verbose: true,
        costs: true,
        ..pgarbor_sql::ir::ExplainOptions::default()
    };
    let session = crate::explain_fmt::ExplainSession {
        planner: PlanOptions::default(),
        settings: Vec::new(),
        query_id: None,
        planning: crate::explain_fmt::PlanningUsage::default(),
        io_timing: false,
    };
    let out_fast = crate::explain_plan(&plan_fast, &explain_opts, &session)?;
    let out_slow = crate::explain_plan(&plan_slow, &explain_opts, &session)?;
    assert_eq!(out_fast, out_slow, "EXPLAIN (VERBOSE, COSTS ON) must match identically");
    // Also ensure plan_fast itself is unchanged and valid.
    if let NodeKind::ModifyTable(m) = &mut plan_fast.root.kind {
        assert!(matches!(&m.input.kind, NodeKind::ValuesScan(vs) if vs.all_const));
    }

    // Same EXPLAIN check for SELECT FROM VALUES with filter.
    let plan_sel_fast = crate::plan(&bound_sel_const.statement, &explain_ctx)?;
    let mut plan_sel_slow = plan_sel_fast.clone();
    if let NodeKind::ValuesScan(vs) = &mut plan_sel_slow.root.kind {
        assert!(vs.all_const);
        vs.all_const = false;
    }
    let sel_out_fast = crate::explain_plan(&plan_sel_fast, &explain_opts, &session)?;
    let sel_out_slow = crate::explain_plan(&plan_sel_slow, &explain_opts, &session)?;
    assert_eq!(sel_out_fast, sel_out_slow, "SELECT VALUES EXPLAIN (VERBOSE, COSTS ON) must match identically");
    Ok(())
}

#[test]
fn sampled_catalog_skips_relation_deps() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let bound = bind_sql(&env, "SELECT * FROM pg_class TABLESAMPLE SYSTEM(10)")?;
    let plan = crate::plan(&bound.statement, &plan_ctx(&env))?;
    assert!(plan.deps.relations.is_empty(), "sampled system catalog must not record catalog OID in plan.deps.relations");
    Ok(())
}

#[test]
#[ignore]
fn bench_bulk_insert_50k_values_plan() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ddl = bind_sql(&env, "create table b_bulk (id int4, val text)")?;
    let spec = match ddl.statement {
        BoundStatement::CreateTable(spec) => spec,
        _ => return Err(PgError::internal("expected CREATE TABLE")),
    };
    let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
    let bound = bind_sql(&env, "insert into b_bulk (id, val) values (1, 'v1')")?;
    let mut ins = match bound.statement {
        BoundStatement::Insert(ins) => ins,
        _ => return Err(PgError::internal("expected INSERT")),
    };
    let rows: Vec<Vec<pgarbor_sql::ir::BoundExpr>> = (1..=50_000i32)
        .map(|i| {
            vec![
                pgarbor_sql::ir::BoundExpr::constant(pgarbor_types::Datum::Int4(i), TypeId::INT4),
                pgarbor_sql::ir::BoundExpr::constant(pgarbor_types::Datum::Text(format!("v{i}")), TypeId::TEXT),
            ]
        })
        .collect();
    let mut clone_times = Vec::with_capacity(9);
    for _ in 0..9 {
        let t0 = std::time::Instant::now();
        let c = rows.to_vec();
        clone_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        drop(c);
    }
    clone_times.sort_by(f64::total_cmp);

    ins.source = pgarbor_sql::ir::InsertSource::Values(rows);
    let stmt = BoundStatement::Insert(ins);
    // Warmup
    let _ = crate::plan(&stmt, &plan_ctx(&env))?;
    let mut times = Vec::with_capacity(9);
    let mut plan_only_times = Vec::with_capacity(9);
    let mut drop_times = Vec::with_capacity(9);
    for _ in 0..9 {
        let t0 = std::time::Instant::now();
        let p = crate::plan(&stmt, &plan_ctx(&env))?;
        let t1 = std::time::Instant::now();
        drop(p);
        let t2 = std::time::Instant::now();
        plan_only_times.push((t1 - t0).as_secs_f64() * 1000.0);
        drop_times.push((t2 - t1).as_secs_f64() * 1000.0);
        times.push((t2 - t0).as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    plan_only_times.sort_by(f64::total_cmp);
    drop_times.sort_by(f64::total_cmp);
    let mut explain_ctx = plan_ctx(&env);
    explain_ctx.options.for_explain = true;
    let _ = crate::plan(&stmt, &explain_ctx)?;
    let mut etimes = Vec::with_capacity(9);
    for _ in 0..9 {
        let t0 = std::time::Instant::now();
        let _ = crate::plan(&stmt, &explain_ctx)?;
        etimes.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    etimes.sort_by(f64::total_cmp);
    eprintln!("rows.to_vec() floor (no drop): median={:.3} ms", clone_times[4]);
    eprintln!("AFTER plan 50k INSERT (plan only): median={:.3} ms (min={:.3} max={:.3})", plan_only_times[4], plan_only_times[0], plan_only_times[8]);
    eprintln!("AFTER plan 50k INSERT (drop only): median={:.3} ms", drop_times[4]);
    eprintln!("AFTER plan 50k INSERT (plan+drop): median={:.3} ms (min={:.3} max={:.3})", times[4], times[0], times[8]);
    eprintln!("AFTER plan 50k INSERT (for_explain=true, plan+drop): median={:.3} ms (min={:.3} max={:.3})", etimes[4], etimes[0], etimes[8]);
    Ok(())
}
