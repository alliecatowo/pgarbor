use super::*;
use pgarbor_types::Datum;
use sqlparser::ast::DateTimeField;

#[test]
fn call_keyword_position_precedes_the_argument() {
    use crate::source::SourceMap;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    for (sql, want) in [("substring( B'1011')", 1), ("substr(x)", 1), ("substring((x))", 1)] {
        let src = SourceMap::new(sql);
        let parsed = Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .and_then(|mut p| p.parse_expr())
            .expect("test expression parses");
        match parsed {
            Expr::Substring { expr, .. } => assert_eq!(call_keyword_pos(&src, &expr), Some(want), "{sql}"),
            _ => unreachable!("test input is a SUBSTRING call"),
        }
    }
}

#[test]
fn record_to_string_io_requires_cast_syntax() -> Result<()> {
    use crate::binder::context::{BindContext, BindSession};
    use pgarbor_catalog::testing;

    let (_kv, env) = testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: Default::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };

    let call = crate::parse_one("SELECT text(ROW(3,4))")?;
    let err = crate::bind(&call, &ctx).err().expect("record-to-text call should fail");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);

    let cast = crate::parse_one("SELECT CAST(ROW(3,4) AS text)")?;
    crate::bind(&cast, &ctx)?;
    Ok(())
}

#[test]
fn defaults_split_at_top_level_only() {
    assert!(split_defaults("").is_empty());
    assert_eq!(split_defaults("0, 0, 0, 0, 0, 0, 0.0"), vec!["0", "0", "0", "0", "0", "0", "0.0"]);
    assert_eq!(split_defaults("'{}'::jsonb, false"), vec!["'{}'::jsonb", "false"]);
    assert_eq!(split_defaults("'a,b'::text, ARRAY[1,2]"), vec!["'a,b'::text", "ARRAY[1,2]"]);
    assert_eq!(split_defaults("'it''s, ok'::text"), vec!["'it''s, ok'::text"]);
    assert_eq!(split_defaults("true, 'use_json_null'::text"), vec!["true", "'use_json_null'::text"]);
}

#[test]
fn extract_fields_are_lower_case_text() {
    assert_eq!(extract_field_name(&DateTimeField::Year), "year");
    assert_eq!(extract_field_name(&DateTimeField::Epoch), "epoch");
    assert_eq!(extract_field_name(&DateTimeField::Millenium), "millennium");
    assert_eq!(extract_field_name(&DateTimeField::Custom(sqlparser::ast::Ident::new("Quarter"))), "quarter");
}

#[test]
fn take_arg_is_single_use() {
    let mut v: Vec<Option<BoundExpr>> = vec![Some(BoundExpr::bool_const(true))];
    assert!(take_arg(&mut v, 0).is_ok());
    assert!(take_arg(&mut v, 0).is_err());
    assert!(take_arg(&mut v, 5).is_err());
}

#[test]
fn whole_row_arg_cross_database_includes_star() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let stmt = crate::parse_one("SELECT pg_typeof(otherdb.s.t.*)").expect("parses");
    let err = crate::bind(&stmt, &ctx).expect_err("must reject cross-database reference");
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "cross-database references are not implemented: otherdb.s.t.*");
}

#[test]
fn variadic_window_function_call_binds() -> Result<()> {
    use crate::binder::context::{BindContext, BindSession};
    use crate::ir::{BoundStatement, ExprKind, QueryBody};
    use pgarbor_catalog::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
    use pgarbor_catalog::model::{ArgMode, CatalogObject, FuncArg, FuncKind, FuncVolatility, Function};
    use pgarbor_catalog::testing;

    let (mut kv, env) = testing::bootstrapped()?;
    let mut func_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        func_oid = t.new_oid()?;
        t.put(CatalogObject::Function(Function {
            oid: func_oid,
            name: "win_var".to_string(),
            namespace: PUBLIC_NAMESPACE,
            owner: BOOTSTRAP_SUPERUSER,
            kind: FuncKind::Window,
            language: 12,
            args: vec![FuncArg {
                name: "xs".to_string(),
                type_oid: oids::INT4_ARRAY,
                mode: ArgMode::Variadic,
                default: None,
            }],
            ret: oids::INT4,
            retset: false,
            volatility: FuncVolatility::Immutable,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 100.0,
            rows: 0.0,
            support: 0,
            body: String::new(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        }))?;
        Ok(())
    })?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: Default::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let stmt = crate::parse_one("SELECT public.win_var(VARIADIC ARRAY[1, 2]) OVER ()")?;
    let BoundStatement::Query(q) = crate::bind(&stmt, &ctx)?.statement else {
        panic!("expected Query");
    };
    let QueryBody::Select(sel) = q.body else {
        panic!("expected Select");
    };
    let ExprKind::WindowFunc(wf) = &sel.target_list[0].expr.kind else {
        panic!("expected WindowFunc");
    };
    assert_eq!(wf.func, func_oid);
    assert_eq!(wf.args.len(), 1);
    assert_eq!(wf.args[0].ty.oid, oids::INT4_ARRAY);
    Ok(())
}

#[test]
fn coerce_call_args_rejects_short_coerce_to() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = crate::binder::context::BindContext {
        env: &env,
        session: crate::binder::context::BindSession { database: "postgres".to_string() },
        io_config: Default::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = crate::source::SourceMap::new("");
    let mut b = Binder::new(&ctx, &src);
    let resolved = ResolvedFunc {
        oid: 0,
        kind: ProcKind::Function,
        coerce_to: vec![oids::INT4],
        arg_order: vec![0, 1],
        nvariadic: 0,
        ndefaults_used: 0,
        ret: TypeId::INT4,
        retset: false,
    };
    let args = vec![
        BoundArg { expr: BoundExpr::new(ExprKind::Const(Datum::Int4(1)), TypeId::INT4), pos: None },
        BoundArg { expr: BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4), pos: None },
    ];
    let err = coerce_call_args(&mut b, &resolved, &args)
        .expect_err("short coerce_to must return an error instead of panicking");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(err.message, "binder: missing argument coercion target");
    Ok(())
}

#[test]
fn pack_variadic_args_rejects_short_coerce_to() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = crate::binder::context::BindContext {
        env: &env,
        session: crate::binder::context::BindSession { database: "postgres".to_string() },
        io_config: Default::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = crate::source::SourceMap::new("");
    let b = Binder::new(&ctx, &src);
    let resolved = ResolvedFunc {
        oid: 0,
        kind: ProcKind::Function,
        coerce_to: vec![oids::INT4],
        arg_order: vec![0, 1],
        nvariadic: 1,
        ndefaults_used: 0,
        ret: TypeId::INT4,
        retset: false,
    };
    let mut coerced = vec![
        Some(BoundExpr::new(ExprKind::Const(Datum::Int4(1)), TypeId::INT4)),
        Some(BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4)),
    ];
    let mut slots = vec![None, None];
    let err = pack_variadic_args(&b, &mut coerced, &mut slots, &resolved, 2, 2, Some(3))
        .expect_err("short coerce_to must return an error instead of panicking");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(err.message, "binder: missing variadic element coercion target");
    assert!(coerced.iter().all(Option::is_some), "coerced args must stay intact on error");
    assert!(slots.iter().all(Option::is_none), "slots must stay intact on error");
    Ok(())
}
