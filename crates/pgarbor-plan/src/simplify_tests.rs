use super::*;
use crate::context::PlanOptions;
use pgarbor_catalog::{testing, CatalogEnv};
use pgarbor_common::SqlState;
use pgarbor_sql::ir::{FuncCallExpr, NullTest as IrNullTest};
use pgarbor_types::catalog_data::{operators_named, CastContext};
use pgarbor_types::cast::plan_cast;

fn int(v: i32) -> BoundExpr {
    BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
}

fn col(attnum: i16, ty: TypeId) -> BoundExpr {
    BoundExpr::column(0, 1, attnum, ty)
}

fn find_op(name: &str, left: TypeId, right: TypeId) -> OpRef {
    let bo = operators_named(name)
        .find(|o| o.left == left.oid && o.right == right.oid)
        .expect("builtin operator for test");
    let p = builtin_proc(bo.proc).expect("builtin proc for test");
    OpRef { op: bo.oid, proc: bo.proc, name: bo.name.to_string(), volatility: p.volatility, strict: p.strict, collation: 0 }
}

fn binop(name: &str, l: BoundExpr, r: BoundExpr, ty: TypeId) -> BoundExpr {
    let o = find_op(name, l.ty, r.ty);
    BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op: o, args: vec![l, r] })), ty, collation: 0 }
}

fn simplify_with(env: &CatalogEnv, e: BoundExpr, params: Option<Vec<Datum>>) -> Result<BoundExpr> {
    let ctx = PlanContext {
        env,
        param_types: Vec::new(),
        param_values: params,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    simplify_expr(&mut st, e)
}

fn simplify(e: BoundExpr) -> Result<BoundExpr> {
    let (_kv, env) = testing::bootstrapped()?;
    simplify_with(&env, e, None)
}

#[test]
fn folds_int_arithmetic() -> Result<()> {
    let out = simplify(binop("+", int(1), int(2), TypeId::INT4))?;
    assert_eq!(out, int(3));
    Ok(())
}

#[test]
fn folds_null_scalar_any_all() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let op = find_op(">=", TypeId::INT4, TypeId::INT4);
    let array = |items| -> Result<Datum> {
        Ok(Datum::Array(Box::new(subscript::construct(TypeId::INT4.oid, items, false)?)))
    };
    let empty = array(vec![])?;
    let nonempty = array(vec![Datum::Int4(1)])?;
    for use_or in [true, false] {
        for (right, expected) in [
            (empty.clone(), Datum::Bool(!use_or)),
            (nonempty.clone(), Datum::Null),
            (Datum::Null, Datum::Null),
        ] {
            let expr = BoundExpr::new(
                ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                    op: op.clone(),
                    use_or,
                    left: BoundExpr::null(TypeId::INT4),
                    right: BoundExpr::constant(right, TypeId::INT4_ARRAY),
                })),
                TypeId::BOOL,
            );
            assert_eq!(
                simplify_with(&env, expr, None)?,
                BoundExpr::constant(expected, TypeId::BOOL),
            );
        }
    }
    Ok(())
}

#[test]
fn folds_inside_comparison() -> Result<()> {
    let input = binop(">", col(1, TypeId::INT4), binop("+", int(1), int(1), TypeId::INT4), TypeId::BOOL);
    let expected = binop(">", col(1, TypeId::INT4), int(2), TypeId::BOOL);
    assert_eq!(simplify(input)?, expected);
    Ok(())
}

#[test]
fn boolean_constants_absorb() -> Result<()> {
    let x = col(1, TypeId::BOOL);
    assert_eq!(simplify(BoundExpr::and_all(vec![BoundExpr::bool_const(true), x.clone()]))?, x);
    assert_eq!(
        simplify(BoundExpr::and_all(vec![BoundExpr::bool_const(false), x.clone()]))?,
        BoundExpr::bool_const(false)
    );
    assert_eq!(
        simplify(BoundExpr::or_all(vec![x.clone(), BoundExpr::bool_const(true)]))?,
        BoundExpr::bool_const(true)
    );
    Ok(())
}

#[test]
fn null_operands_in_boolean_ops() -> Result<()> {
    let x = col(1, TypeId::BOOL);
    let null = BoundExpr::null(TypeId::BOOL);
    assert_eq!(
        simplify(BoundExpr::and_all(vec![null.clone(), BoundExpr::bool_const(false)]))?,
        BoundExpr::bool_const(false)
    );
    assert_eq!(simplify(BoundExpr::and_all(vec![null.clone(), BoundExpr::bool_const(true)]))?, null);
    assert_eq!(
        simplify(BoundExpr::or_all(vec![null.clone(), BoundExpr::bool_const(true)]))?,
        BoundExpr::bool_const(true)
    );
    // NULL AND x keeps the node.
    let kept = simplify(BoundExpr::and_all(vec![null.clone(), x.clone()]))?;
    assert!(matches!(kept.kind, ExprKind::Bool(ref b) if b.op == BoolOp::And && b.args.len() == 2));
    Ok(())
}

#[test]
fn stable_function_is_not_folded() -> Result<()> {
    let call = BoundExpr::new(
        ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: 1299,
            name: "now".to_string(),
            args: Vec::new(),
            variadic: false,
            retset: false,
            volatility: Volatility::Stable,
            strict: true,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation: 0,
            packed_arg: false, written_args: None,
        })),
        TypeId::of(1184),
    );
    let out = simplify(call)?;
    assert!(matches!(out.kind, ExprKind::FuncCall(_)));
    Ok(())
}

#[test]
fn division_by_zero_surfaces_22012() {
    let r = simplify(binop("/", int(1), int(0), TypeId::INT4));
    assert!(matches!(r, Err(ref e) if e.sqlstate == SqlState::DIVISION_BY_ZERO));
}

#[test]
fn searched_case_with_true_condition() -> Result<()> {
    let case = BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr {
            arg: None,
            arms: vec![CaseArm { cond: BoundExpr::bool_const(true), result: int(1) }],
            default: Some(Box::new(int(2))),
        })),
        TypeId::INT4,
    );
    assert_eq!(simplify(case)?, int(1));
    Ok(())
}

#[test]
fn dead_case_arm_is_not_evaluated() -> Result<()> {
    // CASE WHEN false THEN 1/0 ELSE 1 END -> 1 (PG never folds the dead result).
    let case = BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr {
            arg: None,
            arms: vec![CaseArm {
                cond: BoundExpr::bool_const(false),
                result: binop("/", int(1), int(0), TypeId::INT4),
            }],
            default: Some(Box::new(int(1))),
        })),
        TypeId::INT4,
    );
    assert_eq!(simplify(case)?, int(1));
    Ok(())
}

#[test]
fn simple_case_substitutes_constant_operand() -> Result<()> {
    // CASE 0 WHEN 0 THEN 1 ELSE 1/0 END -> 1
    let test_value = BoundExpr::new(ExprKind::CaseTestValue, TypeId::INT4);
    let case = BoundExpr::new(
        ExprKind::Case(Box::new(CaseExpr {
            arg: Some(Box::new(int(0))),
            arms: vec![CaseArm {
                cond: binop("=", test_value, int(0), TypeId::BOOL),
                result: int(1),
            }],
            default: Some(Box::new(binop("/", int(1), int(0), TypeId::INT4))),
        })),
        TypeId::INT4,
    );
    assert_eq!(simplify(case)?, int(1));
    Ok(())
}

#[test]
fn coalesce_drops_leading_null() -> Result<()> {
    let x = col(1, TypeId::INT4);
    let c = BoundExpr::new(
        ExprKind::Coalesce(vec![BoundExpr::null(TypeId::INT4), x.clone()]),
        TypeId::INT4,
    );
    assert_eq!(simplify(c)?, BoundExpr::new(ExprKind::Coalesce(vec![x]), TypeId::INT4));
    Ok(())
}

#[test]
fn negation_uses_negator_operator() -> Result<()> {
    let input = BoundExpr::not(binop("<", col(1, TypeId::INT4), int(1), TypeId::BOOL));
    let expected = binop(">=", col(1, TypeId::INT4), int(1), TypeId::BOOL);
    assert_eq!(simplify(input)?, expected);
    Ok(())
}

#[test]
fn double_negation_cancels() -> Result<()> {
    let x = col(1, TypeId::BOOL);
    assert_eq!(simplify(BoundExpr::not(BoundExpr::not(x.clone())))?, x);
    Ok(())
}

#[test]
fn negated_null_test_flips() -> Result<()> {
    let x = col(1, TypeId::INT4);
    let is_null = BoundExpr::new(
        ExprKind::NullTest(Box::new(IrNullTest { arg: x.clone(), is_null: true, row_semantics: false })),
        TypeId::BOOL,
    );
    let expected = BoundExpr::new(
        ExprKind::NullTest(Box::new(IrNullTest { arg: x, is_null: false, row_semantics: false })),
        TypeId::BOOL,
    );
    assert_eq!(simplify(BoundExpr::not(is_null))?, expected);
    Ok(())
}

#[test]
fn null_test_on_constant_folds() -> Result<()> {
    let t = BoundExpr::new(
        ExprKind::NullTest(Box::new(IrNullTest { arg: int(1), is_null: true, row_semantics: false })),
        TypeId::BOOL,
    );
    assert_eq!(simplify(t)?, BoundExpr::bool_const(false));
    Ok(())
}

#[test]
fn params_fold_only_with_values() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let p = BoundExpr::param(1, TypeId::INT4);
    assert_eq!(simplify_with(&env, p.clone(), Some(vec![Datum::Int4(5)]))?, int(5));
    assert_eq!(simplify_with(&env, p.clone(), None)?, p);
    Ok(())
}

#[test]
fn constant_cast_folds() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let plan = plan_cast(&env, TypeId::INT4, TypeId::INT8, CastContext::Explicit)?;
    let cast = BoundExpr::new(
        ExprKind::Cast(Box::new(CastExpr { arg: int(1), plan, form: pgarbor_sql::ir::CoercionForm::Explicit })),
        TypeId::INT8,
    );
    assert_eq!(simplify_with(&env, cast, None)?, BoundExpr::constant(Datum::Int8(1), TypeId::INT8));
    Ok(())
}

#[test]
fn bytea_output_cast_is_not_folded() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let plan = plan_cast(&env, TypeId::BYTEA, TypeId::TEXT, CastContext::Explicit)?;
    let cast = BoundExpr::new(
        ExprKind::Cast(Box::new(CastExpr {
            arg: BoundExpr::constant(Datum::Bytea(vec![0xff]), TypeId::BYTEA),
            plan,
            form: pgarbor_sql::ir::CoercionForm::Explicit,
        })),
        TypeId::TEXT,
    );
    assert_eq!(simplify_with(&env, cast.clone(), None)?, cast);
    Ok(())
}

#[test]
fn quals_drop_true_and_collapse_on_false() -> Result<()> {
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
    let cmp = binop("=", col(1, TypeId::INT4), int(1), TypeId::BOOL);
    let kept = simplify_quals(
        &mut st,
        vec![BoundExpr::bool_const(true), cmp.clone(), col(2, TypeId::BOOL)],
    )?;
    assert_eq!(kept, vec![cmp.clone(), col(2, TypeId::BOOL)]);
    let collapsed = simplify_quals(&mut st, vec![cmp, BoundExpr::bool_const(false)])?;
    assert_eq!(collapsed, vec![BoundExpr::bool_const(false)]);
    Ok(())
}

#[test]
fn split_and_make_round_trip() {
    let a = col(1, TypeId::BOOL);
    let b = col(2, TypeId::BOOL);
    let c = col(3, TypeId::BOOL);
    let all = BoundExpr::and_all(vec![a.clone(), BoundExpr::and_all(vec![b.clone(), c.clone()])]);
    assert_eq!(split_conjuncts(all), vec![a.clone(), b, c]);
    assert_eq!(make_and(Vec::new()), None);
    assert_eq!(make_and(vec![a.clone()]), Some(a));
}

#[test]
fn simplify_join_quals_preserves_null_boolean() -> Result<()> {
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
    let null_bool = BoundExpr::null(TypeId::BOOL);
    assert_eq!(simplify_quals(&mut st, vec![null_bool.clone()])?, vec![BoundExpr::bool_const(false)]);
    assert_eq!(simplify_join_quals(&mut st, vec![null_bool.clone()])?, vec![null_bool.clone()]);
    // An explicit false still collapses outer-join quals to false.
    assert_eq!(
        simplify_join_quals(&mut st, vec![null_bool, BoundExpr::bool_const(false)])?,
        vec![BoundExpr::bool_const(false)],
    );
    Ok(())
}

#[test]
fn dummy_domain_cast_collapses_while_constrained_builtin_stays() -> Result<()> {
    use pgarbor_sql::ir::{CoerceToDomain, CoercionForm};
    let (_kv, env) = testing::bootstrapped()?;
    // ((f1)::information_schema.sql_identifier)::name -> f1
    let sql_ident = TypeId::of(13312);
    let f1 = col(1, TypeId::NAME);
    let to_dom = BoundExpr::new(
        ExprKind::CoerceToDomain(Box::new(CoerceToDomain {
            arg: f1.clone(),
            domain: sql_ident.oid,
            form: CoercionForm::Explicit,
            pos: None,
        })),
        sql_ident,
    );
    let back_to_name = BoundExpr::new(
        ExprKind::Cast(Box::new(CastExpr {
            arg: to_dom,
            plan: CastPlan { from: sql_ident, to: TypeId::NAME, context: CastContext::Implicit, steps: vec![CastStep::Relabel] },
            form: CoercionForm::Implicit,
        })),
        TypeId::NAME,
    );
    assert_eq!(simplify_with(&env, back_to_name, None)?, f1);

    // ((c1)::information_schema.cardinal_number)::int4 must stay wrapped (has CHECK >= 0).
    let card = TypeId::of(13307);
    let c1 = col(2, TypeId::INT4);
    let to_card = BoundExpr::new(
        ExprKind::CoerceToDomain(Box::new(CoerceToDomain {
            arg: c1,
            domain: card.oid,
            form: CoercionForm::Explicit,
            pos: None,
        })),
        card,
    );
    let back_to_int = BoundExpr::new(
        ExprKind::Cast(Box::new(CastExpr {
            arg: to_card,
            plan: CastPlan { from: card, to: TypeId::INT4, context: CastContext::Implicit, steps: vec![CastStep::Relabel] },
            form: CoercionForm::Implicit,
        })),
        TypeId::INT4,
    );
    let kept = simplify_with(&env, back_to_int, None)?;
    assert!(matches!(kept.kind, ExprKind::Cast(ref c) if matches!(c.arg.kind, ExprKind::CoerceToDomain(_))));
    Ok(())
}

#[test]
fn plpgsql_fold_respects_volatility_strict_acl_errors_and_reentrancy() -> Result<()> {
    use std::cell::Cell;
    use std::rc::Rc;

    let make_env = |volatility: FuncVolatility, strict: bool, secdef: bool, has_config: bool| -> Result<(CatalogEnv, Oid)> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut oid = 0;
        let f = Function {
            oid: 0,
            name: "f_pl".into(),
            namespace: 2200,
            owner: 10,
            language: pgarbor_catalog::builtin::LANG_PLPGSQL,
            kind: FuncKind::Function,
            volatility,
            strict,
            leakproof: false,
            security_definer: secdef,
            parallel: b's',
            ret: TypeId::INT4.oid,
            retset: false,
            cost: 100.0,
            rows: 0.0,
            args: vec![pgarbor_catalog::model::FuncArg {
                name: "i".into(),
                type_oid: TypeId::INT4.oid,
                mode: pgarbor_catalog::model::ArgMode::In,
                default: None,
            }],
            support: 0,
            config: if has_config { vec!["search_path=public".into()] } else { Vec::new() },
            body: "BEGIN RETURN i; END;".into(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            oid = t.create_function(&f, false)?;
            Ok(())
        })?;
        Ok((env, oid))
    };

    let call_expr = |oid: Oid, vol: Volatility, strict: bool, arg: BoundExpr| {
        BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: oid,
                name: "f_pl".into(),
                args: vec![arg],
                variadic: false,
                retset: false,
                volatility: vol,
                strict,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                identity_next: false,
                input_collation: 0,
                packed_arg: false,
                written_args: None,
            })),
            TypeId::INT4,
        )
    };

    let (env, oid) = make_env(FuncVolatility::Immutable, true, false, false)?;
    let calls = Rc::new(Cell::new(0usize));
    let calls_cb = Rc::clone(&calls);
    let guard = crate::context::install_plpgsql_evaluator(Rc::new(move |f_oid, args, _, _, _| {
        calls_cb.set(calls_cb.get() + 1);
        assert_eq!(f_oid, oid);
        // Re-entrant lookup must return None instead of recursing.
        assert_eq!(crate::context::try_eval_plpgsql(f_oid, args, &[TypeId::INT4], TypeId::INT4, 0), None);
        args.first().cloned()
    }));

    // Immutable with constant arg folds via callback.
    assert_eq!(simplify_with(&env, call_expr(oid, Volatility::Immutable, true, int(7)), None)?, int(7));
    assert_eq!(calls.get(), 1);
    // Strict NULL constant folds without invoking callback.
    let null_call = call_expr(oid, Volatility::Immutable, true, BoundExpr::null(TypeId::INT4));
    assert_eq!(simplify_with(&env, null_call, None)?, BoundExpr::null(TypeId::INT4));
    assert_eq!(calls.get(), 1);
    // Non-constant arg does not invoke callback.
    let col_call = call_expr(oid, Volatility::Immutable, true, col(1, TypeId::INT4));
    assert_eq!(simplify_with(&env, col_call.clone(), None)?, col_call);
    assert_eq!(calls.get(), 1);

    // Callback returning None (e.g. error) keeps FuncCall cleanly.
    let guard_err = crate::context::install_plpgsql_evaluator(Rc::new(|_, _, _, _, _| None));
    let imm_call = call_expr(oid, Volatility::Immutable, true, int(9));
    assert_eq!(simplify_with(&env, imm_call.clone(), None)?, imm_call);
    // Drop outer guard before inner guard: out-of-order drop keeps stack intact.
    drop(guard);
    assert_eq!(simplify_with(&env, imm_call.clone(), None)?, imm_call);
    drop(guard_err);

    // Stable / security_definer / config functions do not invoke callback.
    let guard2 = crate::context::install_plpgsql_evaluator(Rc::new(|_, _, _, _, _| Some(int(99).as_const().unwrap().clone())));
    let (env_s, oid_s) = make_env(FuncVolatility::Stable, true, false, false)?;
    let sc = call_expr(oid_s, Volatility::Stable, true, int(1));
    assert_eq!(simplify_with(&env_s, sc.clone(), None)?, sc);
    let (env_sd, oid_sd) = make_env(FuncVolatility::Immutable, true, true, false)?;
    let sdc = call_expr(oid_sd, Volatility::Immutable, true, int(1));
    assert_eq!(simplify_with(&env_sd, sdc.clone(), None)?, sdc);
    let (env_cfg, oid_cfg) = make_env(FuncVolatility::Immutable, true, false, true)?;
    let cfgc = call_expr(oid_cfg, Volatility::Immutable, true, int(1));
    assert_eq!(simplify_with(&env_cfg, cfgc.clone(), None)?, cfgc);
    drop(guard2);
    Ok(())
}
