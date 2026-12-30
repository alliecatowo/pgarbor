use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalNode, LogicalPlan};
use crate::optimizer::initsplan::{Clause, Problem};
use pgarbor_sql::ir::{OpExpr, OpRef};
use pgarbor_types::TypeId;

#[test]
fn paraminfo_extracts_outer_column_as_extra_binary_cache_key() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 0,
            source: crate::logical::ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: Vec::new(),
        level: 1,
    });
    let t2_hundred = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let t0_ten = BoundExpr::column(1, 1, 2, TypeId::INT4);
    let t1_unique1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let plus = OpRef { op: 551, name: "+".into(), proc: 177, strict: true, collation: 0, volatility: pgarbor_types::catalog_data::Volatility::Immutable };
    let sum_expr = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: plus, args: vec![t2_hundred, t0_ten.clone()] })), TypeId::INT4);
    let eq = OpRef { op: 96, name: "=".into(), proc: 65, strict: true, collation: 0, volatility: pgarbor_types::catalog_data::Volatility::Immutable };
    let join_expr = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: eq, args: vec![sum_expr.clone(), t1_unique1] })), TypeId::BOOL);
    let clause = Clause {
        expr: join_expr,
        required: Relids::one(1).with(2),
        relids: Relids::one(1).with(2),
        left: Relids::one(2),
        right: Relids::one(1),
        outer: Relids::EMPTY,
        joins: true,
        filters: false,
        constant: false,
        families: Rc::new(vec![1976]),
        hashes: true,
        security: 0,
        left_class: None,
        right_class: None,
        serial: 1,
        made_for: None,
        selectivity: None,
        has_clone: false,
        is_clone: false,
        incompatible: Relids::EMPTY,
    };
    let p = Problem {
        level: 1,
        entries: Vec::new(),
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: vec![clause],
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 1,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let inner_rel = root.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Base,
        Relids::one(1),
        10.0,
        8.0,
    ));
    let mut inner_path = root.blank_path(inner_rel, super::super::pathnodes::PathNode::Dummy);
    inner_path.ppi_clauses = vec![0];
    let (keys, binary) = root.paraminfo_get_equal_hashops(&st, &inner_path, Relids::one(2), Relids::one(1), Vec::new()).unwrap();
    assert_eq!(keys, vec![sum_expr, t0_ten]);
    assert!(binary);
    // Constant lateral placeholder expressions must not become Memoize cache keys.
    let const_phv = BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4);
    let mut empty_path = root.blank_path(inner_rel, super::super::pathnodes::PathNode::Dummy);
    empty_path.ppi_clauses = Vec::new();
    let (const_keys, _) = root
        .paraminfo_get_equal_hashops(&st, &empty_path, Relids::one(2), Relids::one(1), vec![const_phv])
        .unwrap();
    assert!(const_keys.is_empty());
    // NULL placeholder keys (e.g. outer-join removed Var `NULL::integer`) remain cache keys.
    let null_phv = BoundExpr::null(TypeId::INT4);
    let (null_keys, null_binary) = root
        .paraminfo_get_equal_hashops(&st, &empty_path, Relids::one(2), Relids::one(1), vec![null_phv.clone()])
        .unwrap();
    assert_eq!(null_keys, vec![null_phv]);
    assert!(null_binary);
    Ok(())
}

#[test]
fn memoize_volatility_allows_immutable_initplan_and_rejects_volatile_or_correlated() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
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
    let dummy = crate::plan::PlanNode::new(
        crate::plan::NodeKind::Result(crate::plan::ResultNode {
            exprs: Vec::new(),
            one_time_filter: None,
            unscanned: Vec::new(),
        }),
        Vec::new(),
    );
    st.subplans.push(crate::plan::SubPlanDef {
        id: 0,
        plan_num: 0,
        kind: pgarbor_sql::ir::SubLinkKind::Scalar,
        plan: dummy.clone(),
        n_params: 0,
        is_initplan: true,
        volatility: pgarbor_types::catalog_data::Volatility::Immutable,
    });
    st.subplans.push(crate::plan::SubPlanDef {
        id: 1,
        plan_num: 1,
        kind: pgarbor_sql::ir::SubLinkKind::Scalar,
        plan: dummy,
        n_params: 0,
        is_initplan: true,
        volatility: pgarbor_types::catalog_data::Volatility::Volatile,
    });
    let mk = |plan_id: u32, args: Vec<BoundExpr>| {
        BoundExpr::new(
            ExprKind::SubPlan(Box::new(pgarbor_sql::ir::SubPlanRef {
                plan_id,
                kind: pgarbor_sql::ir::SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args,
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::INT4,
        )
    };
    assert!(!memoize_is_volatile(&st, &mk(0, Vec::new())));
    assert!(memoize_is_volatile(&st, &mk(1, Vec::new())));
    assert!(!memoize_is_volatile(&st, &mk(0, vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)])));
    assert!(memoize_is_volatile(&st, &mk(0, vec![mk(1, Vec::new())])));
    Ok(())
}

#[test]
fn select_mergejoin_clauses_checks_commutator_for_user_operator() -> Result<()> {
    use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
    use pgarbor_types::names::TypeName;

    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let tn = |name: &str| TypeName {
        schema: if name == "int8" { None } else { Some("public".to_string()) },
        name: name.to_string(),
        quoted: false,
        typmods: Vec::new(),
        deferred_typmod: None,
        array_dims: 0,
        interval_range: None,
    };
    let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
    let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
    let mut a1 = 0;
    let mut op_oid = 0;
    let mk_io = |name: &str, arg: pgarbor_common::Oid, ret: pgarbor_common::Oid, body: &str| pgarbor_catalog::model::Function {
        oid: 0,
        name: name.to_string(),
        namespace: 2200,
        owner: 10,
        kind: pgarbor_catalog::model::FuncKind::Function,
        language: 12,
        args: vec![pgarbor_catalog::model::FuncArg {
            name: String::new(),
            type_oid: arg,
            mode: pgarbor_catalog::model::ArgMode::In,
            default: None,
        }],
        ret,
        retset: false,
        volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
        strict: true,
        security_definer: false,
        leakproof: false,
        parallel: b's',
        cost: 1.0,
        rows: 0.0,
        support: 0,
        body: body.to_string(),
        probin: None,
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
    };
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        let s1 = t.create_shell_type(&qn("int8alias1"))?;
        t.create_function(&mk_io("int8alias1in", 2275, s1, "int8in"), false)?;
        t.create_function(&mk_io("int8alias1out", s1, 2275, "int8out"), false)?;
        a1 = t.create_base_type(&qn("int8alias1"), &[
            def("input", Some(DefVal::Oper(qn("int8alias1in")))),
            def("output", Some(DefVal::Oper(qn("int8alias1out")))),
            def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
        ])?;
        let mut eq_fn = mk_io("int8alias1eq", 20, 16, "int8eq");
        eq_fn.args.push(pgarbor_catalog::model::FuncArg {
            name: String::new(),
            type_oid: a1,
            mode: pgarbor_catalog::model::ArgMode::In,
            default: None,
        });
        t.create_function(&eq_fn, false)?;
        let defs = vec![
            def("procedure", Some(DefVal::Oper(qn("int8alias1eq")))),
            def("leftarg", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
            def("rightarg", Some(DefVal::Type { tn: tn("int8alias1"), setof: false, qname: None })),
            def("merges", None),
        ];
        op_oid = t.create_operator(&qn("="), &defs)?;
        Ok(())
    })?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions { enable_hashjoin: false, enable_mergejoin: true, ..PlanOptions::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let lp = crate::logical::LogicalPlan {
        node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 0,
            source: crate::logical::ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2],
        level: 0,
    };
    let mut p = super::super::initsplan::Problem {
        level: 0,
        entries: Vec::new(),
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).or(Relids::one(2)),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: vec![Relids::one(1).or(Relids::one(2))],
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (8, 8),
        shares: None,
        view: None,
    };
    // t2.a = t1.b where `=` has merges=true, hashes=false, commutator=0.
    let expr = super::super::equivclass::operation(
        &env,
        op_oid,
        0,
        BoundExpr::column(0, 2, 1, TypeId::INT8),
        BoundExpr::column(0, 1, 2, TypeId::of(a1)),
    ).ok_or_else(|| pgarbor_common::PgError::internal("missing op"))?;
    let mut clause = p.condition(&st, expr, Relids::one(1).or(Relids::one(2)));
    clause.filters = false;
    p.clauses.push(clause);
    let mut info = PlannerInfo::new(p, Rc::new(lp), &crate::paths::Goal::default());
    let both = Relids::one(1).or(Relids::one(2));
    let (r_t2_t1, allowed_t2_t1) = info.select_mergejoin_clauses(&st, both, (Relids::one(2), Relids::one(1)), &[0], JoinType::Full);
    assert!(r_t2_t1.is_empty());
    assert!(allowed_t2_t1, "expected outer_is_left=true to allow FULL MERGE JOIN");
    let (r_t1_t2, allowed_t1_t2) = info.select_mergejoin_clauses(&st, both, (Relids::one(1), Relids::one(2)), &[0], JoinType::Full);
    assert!(r_t1_t2.is_empty());
    assert!(!allowed_t1_t2, "expected outer_is_left=false without commutator to disallow FULL MERGE JOIN");
    Ok(())
}

#[test]
fn user_alias_hashable_requires_hashes_and_hash_opfamily() -> Result<()> {
    use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
    use pgarbor_types::names::TypeName;

    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let tn = |name: &str| TypeName {
        schema: if name == "int8" { None } else { Some("public".to_string()) },
        name: name.to_string(),
        quoted: false,
        typmods: Vec::new(),
        deferred_typmod: None,
        array_dims: 0,
        interval_range: None,
    };
    let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
    let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
    let mk_fn = |name: &str, args: Vec<pgarbor_common::Oid>, ret: pgarbor_common::Oid, body: &str| pgarbor_catalog::model::Function {
        oid: 0,
        name: name.to_string(),
        namespace: 2200,
        owner: 10,
        kind: pgarbor_catalog::model::FuncKind::Function,
        language: 12,
        args: args
            .into_iter()
            .map(|type_oid| pgarbor_catalog::model::FuncArg {
                name: String::new(),
                type_oid,
                mode: pgarbor_catalog::model::ArgMode::In,
                default: None,
            })
            .collect(),
        ret,
        retset: false,
        volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
        strict: true,
        security_definer: false,
        leakproof: false,
        parallel: b's',
        cost: 1.0,
        rows: 0.0,
        support: 0,
        body: body.to_string(),
        probin: None,
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
    };
    let mut a1 = 0;
    let mut op_oid = 0;
    let (_, env_no_hash) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        let s1 = t.create_shell_type(&qn("int8alias1"))?;
        t.create_function(&mk_fn("int8alias1in", vec![2275], s1, "int8in"), false)?;
        t.create_function(&mk_fn("int8alias1out", vec![s1], 2275, "int8out"), false)?;
        a1 = t.create_base_type(
            &qn("int8alias1"),
            &[
                def("input", Some(DefVal::Oper(qn("int8alias1in")))),
                def("output", Some(DefVal::Oper(qn("int8alias1out")))),
                def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
            ],
        )?;
        t.create_function(&mk_fn("int8alias1eq", vec![20, a1], 16, "int8eq"), false)?;
        op_oid = t.create_operator(
            &qn("="),
            &[
                def("procedure", Some(DefVal::Oper(qn("int8alias1eq")))),
                def("leftarg", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
                def("rightarg", Some(DefVal::Type { tn: tn("int8alias1"), setof: false, qname: None })),
                def("merges", None),
            ],
        )?;
        Ok(())
    })?;
    let make_clause = |env: &pgarbor_catalog::CatalogEnv, st: &PlannerState| -> Result<super::super::initsplan::Clause> {
        let mut p = super::super::initsplan::Problem {
            level: 0,
            entries: Vec::new(),
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: vec![Relids::one(1).with(2)],
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (8, 8),
            shares: None,
            view: None,
        };
        let expr = super::super::equivclass::operation(
            env,
            op_oid,
            0,
            BoundExpr::column(0, 1, 1, TypeId::INT8),
            BoundExpr::column(0, 2, 1, TypeId::of(a1)),
        )
        .ok_or_else(|| pgarbor_common::PgError::internal("missing op"))?;
        let mut c = p.condition(st, expr, Relids::one(1).with(2));
        c.filters = false;
        Ok(c)
    };
    let ctx1 = PlanContext {
        env: &env_no_hash,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st1 = PlannerState::new(&ctx1);
    assert!(!user_alias_hashable(&st1, &make_clause(&env_no_hash, &st1)?));

    let (_, env_with_hash) = pgarbor_catalog::testing::run(&mut kv, &env_no_hash, |t| {
        t.alter_operator_set(
            &pgarbor_catalog::ddl::ext_spec::OperRef {
                name: qn("="),
                left: Some(tn("int8")),
                right: Some(tn("int8alias1")),
            },
            &[def("hashes", None)],
        )?;
        t.alter_opfamily_add(
            &QName { schema: Some("pg_catalog".to_string()), name: "integer_ops".to_string() },
            "hash",
            &[pgarbor_catalog::ddl::ext_spec::OpClassItemSpec::Operator {
                number: 1,
                op: qn("="),
                types: Some((Some(tn("int8")), Some(tn("int8alias1")))),
                order_family: None,
            }],
        )?;
        Ok(())
    })?;
    let ctx2 = PlanContext {
        env: &env_with_hash,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st2 = PlannerState::new(&ctx2);
    assert!(user_alias_hashable(&st2, &make_clause(&env_with_hash, &st2)?));
    Ok(())
}
