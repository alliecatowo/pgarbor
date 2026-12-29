use super::*;
use crate::context::{PlanContext, PlanOptions};
use pgarbor_catalog::testing;

#[test]
fn merging_classes_preserves_derived_clauses_with_shifted_indices() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let mut p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls: super::super::relids::NullSets::new(),
        base: Relids::EMPTY,
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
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
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
    let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
        operation(&env, 96, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
    };
    let c1 = p.condition(&st, eq(col(1, 1), col(2, 1))?, Relids::one(1).or(Relids::one(2)));
    let c2 = p.condition(&st, eq(col(3, 1), col(4, 1))?, Relids::one(3).or(Relids::one(4)));
    assert!(p.equate(&st, c1, 0)?.is_none());
    assert!(p.equate(&st, c2, 0)?.is_none());
    // Seed a derived clause on class 1 referencing members (0, 1) of class 1.
    let seeded = p.compare(&st, 1, 96, (0, 1), true);
    assert!(seeded.is_some());
    let bridge = p.condition(&st, eq(col(2, 1), col(3, 1))?, Relids::one(2).or(Relids::one(3)));
    assert!(p.equate(&st, bridge, 0)?.is_none());
    let merged = p.classes.get(0);
    assert_eq!(merged.members.len(), 4);
    assert!(merged.derived.iter().any(|((l, r, all), c)| (*l, *r, *all) == (2, 3, true) && Some(*c) == seeded));
    assert_eq!(p.compare(&st, 0, 96, (2, 3), true), seeded);
    Ok(())
}

fn setup_int8_aliases() -> Result<(pgarbor_catalog::env::CatalogEnv, [Oid; 2], [Oid; 4])> {
    use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, OpClassItemSpec, QName};
    use pgarbor_types::names::TypeName;

    let (mut kv, env) = testing::bootstrapped()?;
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
    let mut a2 = 0;
    let mut ops = [0; 4];
    let mk_io = |name: &str, arg: Oid, ret: Oid, body: &str| pgarbor_catalog::model::Function {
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
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let s1 = t.create_shell_type(&qn("int8alias1"))?;
        let s2 = t.create_shell_type(&qn("int8alias2"))?;
        t.create_function(&mk_io("int8alias1in", 2275, s1, "int8in"), false)?;
        t.create_function(&mk_io("int8alias1out", s1, 2275, "int8out"), false)?;
        t.create_function(&mk_io("int8alias2in", 2275, s2, "int8in"), false)?;
        t.create_function(&mk_io("int8alias2out", s2, 2275, "int8out"), false)?;
        let mk_type = |in_fn: &str, out_fn: &str| vec![
            def("input", Some(DefVal::Oper(qn(in_fn)))),
            def("output", Some(DefVal::Oper(qn(out_fn)))),
            def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
        ];
        a1 = t.create_base_type(&qn("int8alias1"), &mk_type("int8alias1in", "int8alias1out"))?;
        a2 = t.create_base_type(&qn("int8alias2"), &mk_type("int8alias2in", "int8alias2out"))?;
        let mk_eq_fn = |name: &str, l: Oid, r: Oid| {
            let mut f = mk_io(name, l, 16, "int8eq");
            f.args.push(pgarbor_catalog::model::FuncArg {
                name: String::new(),
                type_oid: r,
                mode: pgarbor_catalog::model::ArgMode::In,
                default: None,
            });
            f
        };
        t.create_function(&mk_eq_fn("int8alias1eq", a1, a1), false)?;
        t.create_function(&mk_eq_fn("int8alias2eq", a2, a2), false)?;
        t.create_function(&mk_eq_fn("int8alias1eq", 20, a1), false)?;
        t.create_function(&mk_eq_fn("int8alias1eq", a1, a2), false)?;
        let mk_eq = |proc_name: &str, l: &str, r: &str| vec![
            def("procedure", Some(DefVal::Oper(qn(proc_name)))),
            def("leftarg", Some(DefVal::Type { tn: tn(l), setof: false, qname: None })),
            def("rightarg", Some(DefVal::Type { tn: tn(r), setof: false, qname: None })),
            def("merges", None),
        ];
        ops[0] = t.create_operator(&qn("="), &mk_eq("int8alias1eq", "int8alias1", "int8alias1"))?;
        ops[1] = t.create_operator(&qn("="), &mk_eq("int8alias2eq", "int8alias2", "int8alias2"))?;
        ops[2] = t.create_operator(&qn("="), &mk_eq("int8alias1eq", "int8", "int8alias1"))?;
        ops[3] = t.create_operator(&qn("="), &mk_eq("int8alias1eq", "int8alias1", "int8alias2"))?;
        let fam = QName { schema: Some("pg_catalog".to_string()), name: "integer_ops".to_string() };
        let items: Vec<OpClassItemSpec> = [
            ("int8alias1", "int8alias1"),
            ("int8alias2", "int8alias2"),
            ("int8", "int8alias1"),
            ("int8alias1", "int8alias2"),
        ]
        .into_iter()
        .map(|(l, r)| OpClassItemSpec::Operator {
            number: i32::from(EQUAL),
            op: qn("="),
            types: Some((Some(tn(l)), Some(tn(r)))),
            order_family: None,
        })
        .collect();
        t.alter_opfamily_add(&fam, "btree", &items)?;
        Ok(())
    })?;
    Ok((env, [a1, a2], ops))
}

#[test]
fn broken_const_class_derives_same_type_without_duplicating_source() -> Result<()> {
    let (env, [a1, a2], [_op_a1_a1, _op_a2_a2, op_i8_a1, op_a1_a2]) = setup_int8_aliases()?;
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
    let blank_problem = || Problem {
        level: 0,
        entries: (0..=2).map(|rt| Some(super::super::initsplan::Entry {
            plan: crate::logical::LogicalPlan {
                node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                    rt_index: rt,
                    source: crate::logical::ScanSource::OneRow,
                    quals: Vec::new(),
                    policies: Vec::new(),
                    with_rowid: false,
                    system: Vec::new(),
                    reads: None,
                })),
                vars: Vec::new(),
                out: Vec::new(),
                rels: vec![rt],
                level: 0,
            },
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 1.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })).collect(),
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
    let col = |rt: u32, att: i16, ty: Oid| BoundExpr::column(0, rt, att, TypeId::of(ty));
    let binop = |op: Oid, l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
        operation(&env, op, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing op"))
    };

    // equivclass:165 with `'42'::int8 = x1` processed before `ff = x1`:
    // must derive `ff = '42'::int8` on rel 1.
    let mut p165 = blank_problem();
    let c_const = p165.condition(&st, binop(op_i8_a1, BoundExpr::constant(pgarbor_types::Datum::Int8(42), TypeId::INT8), col(2, 2, a1))?, Relids::one(2));
    let c_join = p165.condition(&st, binop(op_i8_a1, col(1, 1, 20), col(2, 2, a1))?, Relids::one(1).or(Relids::one(2)));
    assert!(p165.equate(&st, c_const, 0)?.is_none());
    assert!(p165.equate(&st, c_join, 0)?.is_none());
    p165.base_equalities(&st)?;
    let rel1_quals: Vec<&BoundExpr> = p165.entry(1).map(|e| e.quals.iter().map(|q| &p165.clauses[*q].expr).collect()).unwrap_or_default();
    assert_eq!(rel1_quals.len(), 1);
    assert!(matches!(&rel1_quals[0].kind, ExprKind::Op(o) if o.args[0] == col(1, 1, 20)));

    // equivclass:188 with `x1 = '42'::int8alias2` processed before `ff = x1`:
    // must NOT duplicate `x1 = '42'::int8alias2` on rel 2.
    let mut p188 = blank_problem();
    let c_const = p188.condition(&st, binop(op_a1_a2, col(2, 2, a1), BoundExpr::constant(pgarbor_types::Datum::Int8(42), TypeId::of(a2)))?, Relids::one(2));
    let c_join = p188.condition(&st, binop(op_i8_a1, col(1, 1, 20), col(2, 2, a1))?, Relids::one(1).or(Relids::one(2)));
    assert!(p188.equate(&st, c_const, 0)?.is_none());
    assert!(p188.equate(&st, c_join, 0)?.is_none());
    p188.base_equalities(&st)?;
    assert_eq!(p188.entry(2).map(|e| e.quals.len()).unwrap_or(0), 1);

    // equivclass:236 with `ec1.ff = 42` and `ec1.ff = ec1.f1` processed before `ss1.x = ec1.f1`:
    // must derive `ss1.x = 42` on rel 2.
    let mut p236 = blank_problem();
    let c1 = p236.condition(&st, binop(410, col(1, 1, 20), BoundExpr::constant(pgarbor_types::Datum::Int8(42), TypeId::INT8))?, Relids::one(1));
    let c2 = p236.condition(&st, binop(op_i8_a1, col(1, 1, 20), col(1, 2, a1))?, Relids::one(1));
    let c3 = p236.condition(&st, binop(op_i8_a1, col(2, 1, 20), col(1, 2, a1))?, Relids::one(1).or(Relids::one(2)));
    assert!(p236.equate(&st, c1, 0)?.is_none());
    assert!(p236.equate(&st, c2, 0)?.is_none());
    assert!(p236.equate(&st, c3, 0)?.is_none());
    p236.base_equalities(&st)?;
    assert_eq!(p236.entry(2).map(|e| e.quals.len()).unwrap_or(0), 1);
    Ok(())
}

fn blank_ec_problem(entries_len: usize, base: Relids) -> Problem {
    let entries = (0..entries_len)
        .map(|rt| {
            Some(super::super::initsplan::Entry {
                plan: crate::logical::LogicalPlan {
                    node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                        rt_index: rt as u32,
                        source: crate::logical::ScanSource::OneRow,
                        quals: Vec::new(),
                        policies: Vec::new(),
                        with_rowid: false,
                        system: Vec::new(),
                        reads: None,
                    })),
                    vars: Vec::new(),
                    out: Vec::new(),
                    rels: vec![rt as u32],
                    level: 0,
                },
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows: 1.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            })
        })
        .collect();
    Problem {
        level: 0,
        entries,
        nulls: super::super::relids::NullSets::new(),
        base,
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: vec![base],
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
    }
}

#[test]
fn child_compare_isolates_operand_order_and_shares_parent_serial() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let base = Relids::one(1).with(2).with(3).with(4);
    let mut p = blank_ec_problem(5, base);
    let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
    let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
        operation(&env, 96, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
    };
    let c1 = p.condition(&st, eq(col(1, 1), col(2, 1))?, Relids::one(1).with(2));
    let c2 = p.condition(&st, eq(col(3, 1), col(4, 1))?, Relids::one(3).with(4));
    assert!(p.equate(&st, c1, 0)?.is_none());
    assert!(p.equate(&st, c2, 0)?.is_none());

    let c_child_a = p.compare_for(&st, Some(10), 1, 96, (0, 1), true).expect("child 10 clause");
    let c_child_b = p.compare_for(&st, Some(20), 1, 96, (1, 0), true).expect("child 20 clause");
    assert_ne!(c_child_a, c_child_b);
    assert_eq!(p.clauses[c_child_a].serial, p.clauses[c_child_b].serial);
    assert_eq!(p.clauses[c_child_a].operands(), Some((&col(3, 1), &col(4, 1))));
    assert_eq!(p.clauses[c_child_b].operands(), Some((&col(4, 1), &col(3, 1))));

    let bridge = p.condition(&st, eq(col(2, 1), col(3, 1))?, Relids::one(2).with(3));
    assert!(p.equate(&st, bridge, 0)?.is_none());
    let merged = p.classes.get(0);
    assert!(merged.derived_child.iter().any(|((rel, l, r, all), c)| (*rel, *l, *r, *all) == (10, 2, 3, true) && *c == c_child_a));
    assert!(merged.derived_child.iter().any(|((rel, l, r, all), c)| (*rel, *l, *r, *all) == (20, 3, 2, true) && *c == c_child_b));
    assert_eq!(p.compare_for(&st, Some(10), 0, 96, (2, 3), true), Some(c_child_a));
    assert_eq!(p.compare_for(&st, Some(20), 0, 96, (3, 2), true), Some(c_child_b));
    Ok(())
}

#[test]
fn join_equalities_for_others_reuses_source_and_child_skips_multirel_inner() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let base = Relids::one(1).with(2).with(3).with(4);
    let mut p = blank_ec_problem(5, base);
    let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
    let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
        operation(&env, 96, 0, l, r).ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
    };
    // Source clause orders col(1, 1) before col(3, 1); `others` pairing is (3, 1) and must reuse the source.
    let c13 = p.condition(&st, eq(col(1, 1), col(3, 1))?, Relids::one(1).with(3));
    let c12 = p.condition(&st, eq(col(1, 1), col(2, 1))?, Relids::one(1).with(2));
    assert!(p.equate(&st, c13, 0)?.is_none());
    assert!(p.equate(&st, c12, 0)?.is_none());
    // Multi-rel member referencing inner rel 2 and rel 3 (models a PHV like COALESCE(t2.a, t1.b)).
    let multi = BoundExpr::new(
        ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr {
            op: pgarbor_sql::ir::OpRef {
                op: 551,
                proc: 177,
                name: "+".to_string(),
                volatility: pgarbor_types::catalog_data::Volatility::Immutable,
                strict: true,
                collation: 0,
            },
            args: vec![col(2, 1), col(3, 1)],
        })),
        TypeId::INT4,
    );
    let c_multi = p.condition(&st, eq(col(1, 1), multi.clone())?, Relids::one(1).with(2).with(3));
    assert!(p.equate(&st, c_multi, 0)?.is_none());

    let (outer, inner) = (Relids::one(1), Relids::one(2));
    let join = Relids::one(1).with(2).with(3);
    let child_out = p.join_equalities_for(&st, Some(7), join, outer, inner, false);
    assert!(child_out.iter().all(|c| p.clauses[*c].operands().is_some_and(|(l, r)| l != &multi && r != &multi)));
    let reused = child_out.iter().find(|c| p.clauses[**c].operands() == Some((&col(1, 1), &col(3, 1))));
    assert!(reused.is_some(), "expected source clause (1, 3) reused in original order");
    assert_eq!(p.clauses[*reused.unwrap()].made_for, None);

    let parent_out = p.join_equalities_for(&st, None, join, outer, inner, false);
    assert!(parent_out.iter().any(|c| p.clauses[*c].operands().is_some_and(|(l, r)| l == &multi || r == &multi)));
    Ok(())
}

#[test]
fn equal_to_const_preserves_single_multi_rel_source_clause_order() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let base = Relids::one(1).with(2);
    let mut p = blank_ec_problem(3, base);
    let c1 = BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4);
    let coalesce = BoundExpr::new(
        ExprKind::Coalesce(vec![BoundExpr::column(0, 2, 1, TypeId::INT4)]),
        TypeId::INT4,
    );
    let expr = operation(&env, 96, 0, c1.clone(), coalesce.clone())
        .ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))?;
    let mut clause = p.condition(&st, expr, base);
    clause.filters = true;
    assert!(p.equate(&st, clause, 0)?.is_none());
    p.base_equalities(&st)?;
    let e1_joins = &p.entry(1).expect("entry 1").joins;
    assert_eq!(e1_joins.len(), 1);
    assert_eq!(p.clauses[e1_joins[0]].operands(), Some((&c1, &coalesce)));
    Ok(())
}
