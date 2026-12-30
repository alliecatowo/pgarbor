use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::plan::{OutCol, ResultNode};
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
use pgarbor_catalog::model::relation::{Persistence, RelKind};
use pgarbor_catalog::{testing, CatalogEnv};
use pgarbor_common::{PgError, Result as PgResult};
use pgarbor_sql::ir::{BoundQuery, BoundStatement, OuterRef};
use pgarbor_types::context::IoConfig;

const INT4: TypeId = TypeId::of(23);

fn col(levels_up: u32, rt_index: u32, attnum: i16) -> BoundExpr {
    BoundExpr::column(levels_up, rt_index, attnum, INT4)
}

fn result_node(exprs: Vec<BoundExpr>) -> PlanNode {
    let out: Vec<OutCol> = exprs.iter().map(|_| OutCol { name: "c".to_string(), ty: INT4 }).collect();
    PlanNode::new(NodeKind::Result(ResultNode { exprs, one_time_filter: None, unscanned: Vec::new() }), out)
}

fn result_exprs(node: &PlanNode) -> Vec<BoundExpr> {
    match &node.kind {
        NodeKind::Result(r) => r.exprs.clone(),
        _ => Vec::new(),
    }
}

#[test]
fn outer_columns_become_parameters() -> PgResult<()> {
    let mut root = result_node(vec![col(1, 1, 2), col(2, 3, 1), col(1, 1, 2), col(0, 1, 1)]);
    let mut corr = Correlation::default();
    correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
    assert_eq!(corr.args, vec![col(0, 1, 2), col(1, 3, 1)]);
    assert_eq!(corr.volatility, Volatility::Immutable);
    let exprs = result_exprs(&root);
    assert_eq!(exprs[0].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
    assert_eq!(exprs[1].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 1 }));
    assert_eq!(exprs[2].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
    assert!(matches!(&exprs[3].kind, ExprKind::Column(c) if c.levels_up == 0));
    Ok(())
}

#[test]
fn references_under_a_nested_loop_skip_its_parameters() -> PgResult<()> {
    let nested_loop = |outer: PlanNode, inner: PlanNode| {
        let kind = NodeKind::NestedLoop(Box::new(crate::plan::NestedLoopNode {
            inner_unique: false,
            join_type: crate::plan::JoinType::Inner,
            outer,
            inner,
            qual: None,
            inner_params: Vec::new(),
        }));
        PlanNode::new(kind, Vec::new())
    };
    let scan = |attnum| result_node(vec![col(1, 1, attnum)]);
    let mut root = nested_loop(scan(1), nested_loop(scan(2), scan(1)));
    let mut corr = Correlation::default();
    correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
    assert_eq!(corr.args, vec![col(0, 1, 1), col(0, 1, 2)]);
    let NodeKind::NestedLoop(top) = &root.kind else { return Err(PgError::internal("not a nested loop")) };
    let NodeKind::NestedLoop(low) = &top.inner.kind else { return Err(PgError::internal("not a nested loop")) };
    let seen: Vec<_> = [&top.outer, &low.outer, &low.inner].iter().map(|n| result_exprs(n)[0].kind.clone()).collect();
    let outer_ref = |levels_up, index| ExprKind::OuterRef(OuterRef { levels_up, index });
    assert_eq!(seen, vec![outer_ref(0, 0), outer_ref(1, 1), outer_ref(2, 0)]);
    Ok(())
}

#[test]
fn nested_sub_plan_args_are_resolved() -> PgResult<()> {
    // A nested sub-plan inside the body whose argument refers to the owner's owner (levels_up 2
    // from the body): after this walk it refers to the owner (levels_up 1 -> parameter).
    let nested = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Exists,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: vec![col(2, 5, 3)],
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    let mut root = result_node(vec![nested]);
    let mut corr = Correlation::default();
    correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
    assert_eq!(corr.args, vec![col(1, 5, 3)]);
    let exprs = result_exprs(&root);
    match &exprs[0].kind {
        ExprKind::SubPlan(sp) => {
            assert_eq!(sp.args, vec![BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }), INT4)]);
        }
        other => return Err(PgError::internal(format!("unexpected kind {other:?}"))),
    }
    Ok(())
}

#[test]
fn plain_expressions_are_untouched() -> PgResult<()> {
    let mut root = result_node(vec![BoundExpr::constant(pgarbor_types::Datum::Null, INT4)]);
    let mut corr = Correlation::default();
    correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
    assert!(corr.args.is_empty());
    assert_eq!(result_exprs(&root)[0].kind, ExprKind::Const(pgarbor_types::Datum::Null));
    Ok(())
}

fn table_spec(name: &str) -> CreateTableSpec {
    CreateTableSpec {
        namespace: 2200,
        name: name.to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", INT4), ColumnSpec::new("d", INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    }
}

/// Catalog with tables `t(a, d)` and `u(a, d)`.
fn two_tables() -> PgResult<CatalogEnv> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("u")).map(|_| ()))?;
    Ok(env)
}

fn bind_query(env: &CatalogEnv, sql: &str) -> PgResult<BoundQuery> {
    let raw = pgarbor_sql::parse_one(sql)?;
    let ctx = pgarbor_sql::BindContext {
        env,
        session: pgarbor_sql::BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let out = pgarbor_sql::bind(&raw, &ctx)?;
    match out.statement {
        BoundStatement::Query(q) => Ok(*q),
        _ => Err(PgError::internal("test statement is not a query")),
    }
}

fn find_subplan(e: &BoundExpr) -> Option<&SubPlanRef> {
    let mut found: Option<&SubPlanRef> = None;
    e.walk(&mut |x| {
        if let ExprKind::SubPlan(sp) = &x.kind {
            if found.is_none() {
                found = Some(&**sp);
            }
        }
        true
    });
    found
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
fn scalar_uncorrelated_is_initplan() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select a from t where a = (select max(d) from u)")?;
    let e = match q.as_select().and_then(|s| s.where_.clone()) {
        Some(e) => e,
        None => return Err(PgError::internal("test query has no WHERE")),
    };
    let ctx = plan_ctx(&env);
    let mut st = PlannerState::new(&ctx);
    let out = process_sublinks(&mut st, e)?;
    let sp = match find_subplan(&out) {
        Some(sp) => sp,
        None => return Err(PgError::internal("no SubPlan produced")),
    };
    assert_eq!(st.subplans.len(), 1);
    assert!(st.subplans[0].is_initplan);
    assert!(sp.args.is_empty());
    Ok(())
}

#[test]
fn sub_plan_keeps_the_collation_of_the_sub_link() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select (select max(d) from u)")?;
    let link = q.as_select().and_then(|s| s.target_list.first().map(|t| t.expr.clone()));
    let Some(link) = link else { return Err(PgError::internal("test query has no target")) };
    let ctx = plan_ctx(&env);
    let mut st = PlannerState::new(&ctx);
    let out = process_sublinks(&mut st, link.collated(950))?;
    assert!(matches!(out.kind, ExprKind::SubPlan(_)));
    assert_eq!(out.collation, 950);
    Ok(())
}

#[test]
fn correlated_scalar_has_one_arg() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select (select max(d) from u where u.a = t.a) from t")?;
    let sel = match q.as_select() {
        Some(s) => s,
        None => return Err(PgError::internal("test query is not a select")),
    };
    let e = sel.target_list[0].expr.clone();
    let ctx = plan_ctx(&env);
    let mut st = PlannerState::new(&ctx);
    let out = process_sublinks(&mut st, e)?;
    let sp = match find_subplan(&out) {
        Some(sp) => sp,
        None => return Err(PgError::internal("no SubPlan produced")),
    };
    assert_eq!(sp.args.len(), 1);
    assert!(matches!(&sp.args[0].kind, ExprKind::Column(c) if c.levels_up == 0));
    assert_eq!(st.subplans[0].n_params, 1);
    assert!(!st.subplans[0].is_initplan);
    Ok(())
}

#[test]
fn uncorrelated_in_is_hashed() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select a from t where a in (select d from u)")?;
    let e = match q.as_select().and_then(|s| s.where_.clone()) {
        Some(e) => e,
        None => return Err(PgError::internal("test query has no WHERE")),
    };
    let ctx = plan_ctx(&env);
    let mut st = PlannerState::new(&ctx);
    let out = process_sublinks(&mut st, e)?;
    let sp = match find_subplan(&out) {
        Some(sp) => sp,
        None => return Err(PgError::internal("no SubPlan produced")),
    };
    assert_eq!(sp.kind, SubLinkKind::Any);
    assert!(sp.use_hash);
    Ok(())
}

#[test]
fn not_in_stays_a_sub_plan() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select a from t where a not in (select d from u)")?;
    let e = match q.as_select().and_then(|s| s.where_.clone()) {
        Some(e) => e,
        None => return Err(PgError::internal("test query has no WHERE")),
    };
    let ctx = plan_ctx(&env);
    let mut st = PlannerState::new(&ctx);
    let out = process_sublinks(&mut st, e)?;
    assert!(find_subplan(&out).is_some());
    assert_eq!(st.subplans.len(), 1);
    Ok(())
}

#[test]
fn nested_correlation_passes_args_down() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select a from t where exists (select 1 from u where exists (select 1 from u as u2 where u2.a = t.a))")?;
    let e = match q.as_select().and_then(|s| s.where_.clone()) {
        Some(e) => e,
        None => return Err(PgError::internal("test query has no WHERE")),
    };
    let ctx = plan_ctx(&env);
    let mut st = PlannerState::new(&ctx);
    let out = process_sublinks(&mut st, e)?;
    // Inner sub-plan is created first (id 0), the outer one second (id 1).
    assert_eq!(st.subplans.len(), 2);
    assert_eq!(st.subplans[0].n_params, 1);
    assert_eq!(st.subplans[1].n_params, 1);
    let sp = match find_subplan(&out) {
        Some(sp) => sp,
        None => return Err(PgError::internal("no SubPlan produced")),
    };
    assert_eq!(sp.plan_id, 1);
    assert!(matches!(&sp.args[0].kind, ExprKind::Column(c) if c.levels_up == 0));
    Ok(())
}

#[test]
fn exists_in_or_converts_to_hashed_any_when_cheaper() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select a from t where (exists(select 1 from u where u.a = t.d) or d < 0)")?;
    let w = match q.as_select().and_then(|s| s.where_.clone()) {
        Some(e) => e,
        None => return Err(PgError::internal("test query has no WHERE")),
    };
    let mut ctx = plan_ctx(&env);
    ctx.options.default_table_rows = 10_000.0;
    let mut st = PlannerState::new(&ctx);
    st.range_tables.insert((0, 1), 16384);
    let out = process_sublinks_in(&mut st, vec![w])?;
    let sp = match find_subplan(&out[0]) {
        Some(sp) => sp,
        None => return Err(PgError::internal("no SubPlan produced")),
    };
    assert_eq!(sp.kind, SubLinkKind::Any);
    assert!(sp.use_hash);
    assert!(sp.args.is_empty());
    assert_eq!(st.subplans.len(), 1);
    assert_eq!(st.subplans[0].plan_num, 1);
    assert!(st.subplans[0].is_initplan);
    Ok(())
}

#[test]
fn not_exists_converts_to_hashed_any_with_unknown_eq_false() -> PgResult<()> {
    let env = two_tables()?;
    let q = bind_query(&env, "select a from t where not exists(select 1 from u where u.a = t.d)")?;
    let w = match q.as_select().and_then(|s| s.where_.clone()) {
        Some(e) => e,
        None => return Err(PgError::internal("test query has no WHERE")),
    };
    let mut ctx = plan_ctx(&env);
    ctx.options.default_table_rows = 10_000.0;
    let mut st = PlannerState::new(&ctx);
    st.range_tables.insert((0, 1), 16384);
    let out = process_sublinks_in(&mut st, vec![w])?;
    let sp = match find_subplan(&out[0]) {
        Some(sp) => sp,
        None => return Err(PgError::internal("no SubPlan produced")),
    };
    assert_eq!(sp.kind, SubLinkKind::Any);
    assert!(sp.use_hash);
    assert!(sp.unknown_eq_false);
    assert_eq!(st.subplans[0].plan_num, 1);
    Ok(())
}

#[test]
fn exists_with_selective_sibling_keeps_exists() -> PgResult<()> {
    // With an index on `u(a)`, probing EXISTS ~50 times (10_000 * DEFAULT_EQ_SEL) is cheaper
    // than scanning all 10_000 rows of `u` to build a hash table.
    let (mut kv, env) = testing::bootstrapped()?;
    let pk_spec = |name: &str| {
        let mut spec = table_spec(name);
        spec.columns[0].not_null = Some(None);
        spec.constraints.push(pgarbor_catalog::ddl::spec::ConstraintSpec::new(
            pgarbor_catalog::ddl::spec::ConstraintSpecKind::PrimaryKey {
                columns: vec!["a".to_string()],
                include: Vec::new(),
            },
        ));
        spec
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&pk_spec("t")).map(|_| ()))?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&pk_spec("u")).map(|_| ()))?;
    let q = bind_query(&env, "select a from t where (exists(select 1 from u where u.a = t.d) or d < 0) and a = 1")?;
    let w = match q.as_select().and_then(|s| s.where_.clone()) {
        Some(e) => e,
        None => return Err(PgError::internal("test query has no WHERE")),
    };
    let quals = crate::simplify::split_conjuncts(w);
    let mut ctx = plan_ctx(&env);
    ctx.options.default_table_rows = 10_000.0;
    let mut st = PlannerState::new(&ctx);
    st.range_tables.insert((0, 1), 16384);
    let out = process_sublinks_in(&mut st, quals)?;
    let sp = match out.iter().find_map(find_subplan) {
        Some(sp) => sp,
        None => return Err(PgError::internal("no SubPlan produced")),
    };
    assert_eq!(sp.kind, SubLinkKind::Exists);
    assert!(!sp.use_hash);
    Ok(())
}

fn bogus_int8_text_env(body: &str) -> PgResult<(CatalogEnv, pgarbor_common::Oid)> {
    use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function};
    let (mut kv, env) = testing::bootstrapped()?;
    let int8_tbl = CreateTableSpec {
        namespace: 2200,
        name: "int8_tbl".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("q1", TypeId::INT8), ColumnSpec::new("q2", TypeId::INT8)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let inner_text = CreateTableSpec {
        namespace: 2200,
        name: "inner_text".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("c1", TypeId::TEXT)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let f = Function {
        oid: 0,
        name: "bogus_int8_text_eq".into(),
        namespace: 2200,
        owner: 10,
        language: 14,
        kind: FuncKind::Function,
        volatility: FuncVolatility::Volatile,
        strict: false,
        leakproof: false,
        security_definer: false,
        parallel: b'u',
        ret: TypeId::BOOL.oid,
        retset: false,
        cost: 100.0,
        rows: 0.0,
        args: vec![
            FuncArg { name: String::new(), type_oid: TypeId::INT8.oid, mode: ArgMode::In, default: None },
            FuncArg { name: String::new(), type_oid: TypeId::TEXT.oid, mode: ArgMode::In, default: None },
        ],
        support: 0,
        config: Vec::new(),
        body: body.into(),
        probin: None,
        sql_body: None,
        extensions: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
    };
    let mut fn_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        use pgarbor_types::names::TypeName;
        t.create_table(&int8_tbl)?;
        t.create_table(&inner_text)?;
        fn_oid = t.create_function(&f, false)?;
        let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
        let tn = |name: &str| TypeName {
            schema: None,
            name: name.to_string(),
            quoted: false,
            typmods: Vec::new(),
            deferred_typmod: None,
            array_dims: 0,
            interval_range: None,
        };
        let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
        let defs = vec![
            def("procedure", Some(DefVal::Oper(qn("bogus_int8_text_eq")))),
            def("leftarg", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
            def("rightarg", Some(DefVal::Type { tn: tn("text"), setof: false, qname: None })),
        ];
        t.create_operator(&qn("="), &defs)?;
        Ok(())
    })?;
    Ok((env, fn_oid))
}

#[test]
fn inlined_any_operator_cases() -> PgResult<()> {
    let bind_ctx_settings = || {
        let (_kv, dummy) = testing::bootstrapped()?;
        Ok(crate::inline::BodySettings::from(pgarbor_sql::BindContext {
            env: &dummy,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        }))
    };
    let explain = |body: &str| -> PgResult<(SubPlanRef, pgarbor_common::Oid, Vec<String>)> {
        let (env, fn_oid) = bogus_int8_text_env(body)?;
        let q = bind_query(&env, "select * from int8_tbl where q1 in (select c1 from inner_text)")?;
        let w = q.as_select().and_then(|s| s.where_.clone()).ok_or_else(|| PgError::internal("missing WHERE"))?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { for_explain: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: crate::inline::FunctionInlining::new(bind_ctx_settings),
        };
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, w)?;
        let sp = find_subplan(&out).cloned().ok_or_else(|| PgError::internal("missing SubPlan"))?;
        let plan = crate::planner::plan_statement(&BoundStatement::Query(Box::new(q)), &ctx)?;
        let sess = crate::explain_fmt::ExplainSession {
            planner: ctx.options.clone(),
            ..Default::default()
        };
        let lines = crate::explain::explain_plan(
            &plan,
            &pgarbor_sql::ir::ExplainOptions { costs: false, ..pgarbor_sql::ir::ExplainOptions::default() },
            &sess,
        )?;
        Ok((sp, fn_oid, lines))
    };

    // Case 1: `$1::text = $2` inlines to `q1::text = param`, hashes with texteq.
    let (sp1, _, lines1) = explain("select $1::text = $2")?;
    assert!(sp1.use_hash, "expected hashed ANY for $1::text = $2, got {sp1:?}");
    assert!(sp1.ops[0].proc < pgarbor_common::FIRST_NORMAL_OID);
    assert_eq!(sp1.test.as_deref().map(|e| e.ty), Some(TypeId::TEXT));
    assert_eq!(
        lines1,
        vec![
            "Seq Scan on int8_tbl",
            "  Filter: (ANY ((q1)::text = (hashed SubPlan 1).col1))",
            "  SubPlan 1",
            "    ->  Seq Scan on inner_text",
        ],
        "unexpected Case 1 EXPLAIN: {lines1:?}"
    );

    // Case 2: `$1::text = $2 and $1::text = $2` hashes with texteq.
    let (sp2, _, lines2) = explain("select $1::text = $2 and $1::text = $2")?;
    assert!(sp2.use_hash, "expected hashed ANY for duplicated AND, got {sp2:?}");
    assert!(sp2.ops[0].proc < pgarbor_common::FIRST_NORMAL_OID);
    assert_eq!(sp2.test.as_deref().map(|e| e.ty), Some(TypeId::TEXT));
    assert!(lines2.iter().any(|l| l.contains("hashed SubPlan 1")), "unexpected Case 2 EXPLAIN: {lines2:?}");
    assert!(!lines2.iter().any(|l| l.contains("Materialize")), "unexpected Case 2 EXPLAIN: {lines2:?}");

    // Case 3: `$2 = $1::text` leaves subplan unhashed and keeps original operator order.
    let (sp3, fn3, lines3) = explain("select $2 = $1::text")?;
    assert!(!sp3.use_hash, "flipped operator must not hash: {sp3:?}");
    assert_eq!(sp3.ops[0].proc, fn3);
    assert!(lines3.iter().any(|l| l.contains("Materialize")), "unexpected Case 3 EXPLAIN: {lines3:?}");

    // Case 4: asymmetric AND leaves subplan unhashed and keeps original operator.
    let (sp4, fn4, lines4) = explain("select $1::text = $2 and $1::text <> $2")?;
    assert!(!sp4.use_hash, "asymmetric AND must not hash: {sp4:?}");
    assert_eq!(sp4.ops[0].proc, fn4);
    assert!(lines4.iter().any(|l| l.contains("Materialize")), "unexpected Case 4 EXPLAIN: {lines4:?}");
    Ok(())
}

#[test]
fn null_lhs_quantified_sublink_materializes_and_prints_null_boolean() -> PgResult<()> {
    let env = two_tables()?;
    for (sql, want_prefix) in [
        ("select a from t where null::int in (select d from u)", "(ANY NULL::boolean)"),
        ("select a from t where coalesce(null::int, null::int) in (select d from u)", "(ANY NULL::boolean)"),
        ("select a from t where null::int = all (select d from u)", "(ALL NULL::boolean)"),
    ] {
        let q = bind_query(&env, sql)?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { for_explain: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let w = q.as_select().and_then(|s| s.where_.clone()).ok_or_else(|| PgError::internal("missing WHERE"))?;
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, w)?;
        let sp = find_subplan(&out).ok_or_else(|| PgError::internal("missing SubPlan"))?;
        assert!(!sp.use_hash, "expected unhashed subplan for {sql}");
        assert!(
            matches!(st.subplans[sp.plan_id as usize].plan.kind, NodeKind::Materialize(_)),
            "expected Materialize for {sql}, got {:?}",
            st.subplans[sp.plan_id as usize].plan.kind
        );
        assert_eq!(st.subplan_tests.get(&sp.plan_id), Some(&BoundExpr::null(TypeId::BOOL)));
        let plan = crate::planner::plan_statement(&BoundStatement::Query(Box::new(q)), &ctx)?;
        let sess = crate::explain_fmt::ExplainSession { planner: ctx.options.clone(), ..Default::default() };
        let lines = crate::explain::explain_plan(
            &plan,
            &pgarbor_sql::ir::ExplainOptions { costs: false, ..pgarbor_sql::ir::ExplainOptions::default() },
            &sess,
        )?;
        let joined = lines.join("\n");
        assert!(joined.contains(want_prefix), "missing {want_prefix} in:\n{joined}");
        assert!(joined.contains("Materialize"), "missing Materialize in:\n{joined}");
        assert!(!joined.contains("hashed SubPlan"), "unexpected hashed SubPlan in:\n{joined}");
    }
    Ok(())
}
