use super::expr_agg_helpers::{grouping_not_allowed, scan_expr, LevelScan};
use super::expr_agg_window::pack_variadic_agg_args;
use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::ir::{BoundQuery, BoundSelect, BoundStatement, ColumnRef, QueryBody, SubLink, SubLinkKind};
use pgarbor_catalog::testing;
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::{Datum, TypeId};

fn bind_sql(sql: &str) -> Result<BoundStatement> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: Default::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    Ok(crate::bind(&crate::parse_one(sql)?, &ctx)?.statement)
}

#[test]
fn grouped_aggregates_feed_window_aggregates() -> Result<()> {
    for sql in [
        "SELECT sum(count(a)) OVER () FROM (VALUES (1)) AS t(a) WHERE a = 42",
        "SELECT sum(count(*)) OVER () FROM (VALUES (1), (2)) AS t(a) GROUP BY a",
        "SELECT sum(sum(a)) OVER (ORDER BY a) FROM (VALUES (1), (2)) AS t(a) GROUP BY a",
    ] {
        let BoundStatement::Query(query) = bind_sql(sql)? else {
            panic!("expected a query: {sql}");
        };
        let QueryBody::Select(select) = &query.body else {
            panic!("expected a SELECT: {sql}");
        };
        assert!(select.has_aggs && select.has_windows, "{sql}");
        let ExprKind::WindowFunc(window) = &select.target_list[0].expr.kind else {
            panic!("expected a window function: {sql}");
        };
        assert!(window.is_agg && window.args[0].contains_local_agg(), "{sql}");
    }
    Ok(())
}

#[test]
fn invalid_aggregate_and_window_nesting_is_rejected() {
    for (sql, state, message) in [
        (
            "SELECT sum(count(*))",
            SqlState::GROUPING_ERROR,
            "aggregate function calls cannot be nested",
        ),
        (
            "SELECT sum(sum(count(*))) OVER ()",
            SqlState::GROUPING_ERROR,
            "aggregate function calls cannot be nested",
        ),
        (
            "SELECT sum(count(*) OVER ()) OVER ()",
            SqlState::WINDOWING_ERROR,
            "window function calls cannot be nested",
        ),
        (
            "SELECT sum(generate_series(1, 2)) OVER ()",
            SqlState::FEATURE_NOT_SUPPORTED,
            "window function calls cannot contain set-returning function calls",
        ),
    ] {
        let err = bind_sql(sql).err().expect("invalid call must fail to bind");
        assert_eq!(err.sqlstate, state, "{sql}");
        assert_eq!(err.message, message, "{sql}");
    }
}

fn col(levels_up: u32) -> BoundExpr {
    BoundExpr::column(levels_up, 1, 1, TypeId::INT4)
}

fn int(v: i32) -> BoundExpr {
    BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
}

fn query_with_where(where_: BoundExpr) -> BoundQuery {
    let mut sel = BoundSelect::empty();
    sel.where_ = Some(where_);
    BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    }
}

#[test]
fn level_without_columns_is_zero() {
    assert_eq!(aggregate_level(&[int(1)], None).unwrap(), 0);
    assert_eq!(aggregate_level(&[], None).unwrap(), 0);
}

#[test]
fn level_is_minimum_over_args_and_filter() {
    assert_eq!(aggregate_level(&[col(0), col(2)], None).unwrap(), 0);
    assert_eq!(aggregate_level(&[col(2), col(1)], None).unwrap(), 1);
    assert_eq!(aggregate_level(&[col(1)], Some(&col(0))).unwrap(), 0);
    assert_eq!(aggregate_level(&[int(1)], Some(&col(1))).unwrap(), 1);
}

#[test]
fn sublink_columns_are_shifted_by_depth() {
    // Sub-select at depth 1 referencing levels_up 1 -> the aggregate's own query (level 0).
    let local = BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: std::sync::Arc::new(query_with_where(col(1))),
        })),
        TypeId::INT4,
    );
    assert_eq!(aggregate_level(&[local], None).unwrap(), 0);

    // Referencing levels_up 2 from depth 1 -> one level above the aggregate's query.
    let outer = BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: std::sync::Arc::new(query_with_where(col(2))),
        })),
        TypeId::INT4,
    );
    assert_eq!(aggregate_level(&[outer], None).unwrap(), 1);
}

#[test]
fn sublink_local_columns_do_not_count() {
    // levels_up 0 inside the sub-select refers to the sub-select itself.
    let inner = BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: std::sync::Arc::new(query_with_where(col(0))),
        })),
        TypeId::INT4,
    );
    assert_eq!(aggregate_level(&[inner], None).unwrap(), 0);
    assert_eq!(aggregate_level(&[col(0)], None).unwrap(), 0);
}

#[test]
fn nested_aggregate_levels_are_collected() {
    let nested = BoundExpr::new(
        ExprKind::Aggref(Box::new(Aggref {
            agg: 2147,
            name: "count".to_string(),
            args: vec![col(1)],
            direct_args: Vec::new(),
            kind: AggKind::Normal,
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            variadic: false,
            levels_up: 1,
        })),
        TypeId::INT8,
    );
    assert_eq!(aggregate_level(&[nested.clone()], None).unwrap(), 1);
    let mut sc = LevelScan::default();
    scan_expr(&nested, 0, &mut sc);
    assert_eq!(sc.agg_levels, vec![1]);
}

#[test]
fn grouping_message_matches_pg() {
    let e = grouping_not_allowed(ExprClause::Where, Some(7));
    assert_eq!(e.message, "grouping operations are not allowed in WHERE");
    assert_eq!(e.sqlstate, SqlState::GROUPING_ERROR);
    assert_eq!(e.position, Some(7));
}

#[test]
fn column_ref_equality_ignores_position() {
    let a = ColumnRef { levels_up: 0, rt_index: 1, attnum: 2, pos: 3 };
    let b = ColumnRef { levels_up: 0, rt_index: 1, attnum: 2, pos: 9 };
    assert_eq!(a, b);
}

#[test]
fn pack_variadic_agg_args_rejects_short_coerce_to() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: Default::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = crate::source::SourceMap::new("");
    let b = Binder::new(&ctx, &src);
    let resolved = ResolvedFunc {
        oid: 0,
        kind: ProcKind::Aggregate,
        coerce_to: vec![oids::INT4],
        arg_order: vec![0, 1],
        nvariadic: 1,
        ndefaults_used: 0,
        ret: TypeId::INT4,
        retset: false,
    };
    let mut args = vec![int(1), int(2)];
    let err = pack_variadic_agg_args(&b, &mut args, &resolved, Some(3), "aggregate call")
        .expect_err("short coerce_to must return an error instead of panicking");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(err.message, "aggregate call: missing variadic element coercion target");
    assert_eq!(args.len(), 2, "args must stay intact on error");
    Ok(())
}

#[test]
fn user_defined_variadic_and_hypothetical_aggregates_bind() -> Result<()> {
    use pgarbor_catalog::model::ext::AggregateDef;
    use pgarbor_catalog::model::{ArgMode, CatalogObject, ExtObject, FuncArg, FuncKind, FuncVolatility, Function};

    let (mut kv, env) = testing::bootstrapped()?;
    let ns = oids::PUBLIC_NAMESPACE;
    let (_r, env) = testing::run(&mut kv, &env, |txn| {
        let least_oid = txn.new_oid()?;
        txn.put(CatalogObject::Function(Function {
            probin: None,
            oid: least_oid,
            name: "least_agg".to_string(),
            namespace: ns,
            owner: 10,
            kind: FuncKind::Aggregate,
            language: 12,
            args: vec![FuncArg { name: "items".to_string(), type_oid: oids::ANYARRAY, mode: ArgMode::Variadic, default: None }],
            ret: oids::ANYELEMENT,
            retset: false,
            volatility: FuncVolatility::Immutable,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 1.0,
            rows: 0.0,
            body: "aggregate_dummy".to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        }))?;
        txn.put_ext(ExtObject::Aggregate(AggregateDef {
            fnoid: least_oid,
            kind: b'n',
            num_direct_args: 0,
            transfn: 0,
            finalfn: 0,
            combinefn: 0,
            serialfn: 0,
            deserialfn: 0,
            mtransfn: 0,
            minvtransfn: 0,
            mfinalfn: 0,
            finalextra: false,
            mfinalextra: false,
            finalmodify: b'r',
            mfinalmodify: b'r',
            sortop: 0,
            transtype: oids::ANYELEMENT,
            transspace: 0,
            mtranstype: 0,
            mtransspace: 0,
            initval: None,
            minitval: None,
        }))?;
        let rank_oid = txn.new_oid()?;
        txn.put(CatalogObject::Function(Function {
            probin: None,
            oid: rank_oid,
            name: "test_rank".to_string(),
            namespace: ns,
            owner: 10,
            kind: FuncKind::Aggregate,
            language: 12,
            args: vec![FuncArg { name: String::new(), type_oid: oids::ANY, mode: ArgMode::Variadic, default: None }],
            ret: oids::INT8,
            retset: false,
            volatility: FuncVolatility::Immutable,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 1.0,
            rows: 0.0,
            body: "aggregate_dummy".to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        }))?;
        txn.put_ext(ExtObject::Aggregate(AggregateDef {
            fnoid: rank_oid,
            kind: b'h',
            num_direct_args: 1,
            transfn: 3971,
            finalfn: 3987,
            combinefn: 0,
            serialfn: 0,
            deserialfn: 0,
            mtransfn: 0,
            minvtransfn: 0,
            mfinalfn: 0,
            finalextra: true,
            mfinalextra: false,
            finalmodify: b'w',
            mfinalmodify: b'w',
            sortop: 0,
            transtype: oids::INTERNAL,
            transspace: 0,
            mtranstype: 0,
            mtransspace: 0,
            initval: None,
            minitval: None,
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

    // Variadic call packed into an ArrayExpr.
    let BoundStatement::Query(q) = crate::bind(&crate::parse_one("SELECT least_agg(1::int8, 2::int8)")?, &ctx)?.statement else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else { panic!("expected select") };
    let ExprKind::Aggref(a) = &sel.target_list[0].expr.kind else { panic!("expected aggref") };
    assert!(a.variadic);
    assert_eq!(a.args.len(), 1);
    assert!(matches!(a.args[0].kind, ExprKind::Array(_)));
    assert_eq!(sel.target_list[0].expr.ty.oid, oids::INT8);

    // Explicit VARIADIC array call.
    let BoundStatement::Query(q) = crate::bind(&crate::parse_one("SELECT least_agg(VARIADIC ARRAY[1::int8, 2::int8])")?, &ctx)?.statement else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else { panic!("expected select") };
    let ExprKind::Aggref(a) = &sel.target_list[0].expr.kind else { panic!("expected aggref") };
    assert!(a.variadic);
    assert_eq!(a.args.len(), 1);
    assert_eq!(a.args[0].ty.oid, oids::INT8_ARRAY);

    // User-defined hypothetical VARIADIC "any" aggregate with type unification.
    let BoundStatement::Query(q) = crate::bind(
        &crate::parse_one("SELECT test_rank(3.0) WITHIN GROUP (ORDER BY x) FROM (VALUES (1),(2),(3)) v(x)")?,
        &ctx,
    )?
    .statement else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = q.body else { panic!("expected select") };
    let ExprKind::Aggref(a) = &sel.target_list[0].expr.kind else { panic!("expected aggref") };
    assert_eq!(a.kind, AggKind::Hypothetical);
    assert_eq!(a.direct_args[0].ty.oid, oids::NUMERIC);
    assert_eq!(a.args[0].ty.oid, oids::NUMERIC);

    // Mismatched hypothetical argument count fails with 42883.
    let err = crate::bind(
        &crate::parse_one("SELECT test_rank(1, 2) WITHIN GROUP (ORDER BY x) FROM (VALUES (1)) v(x)")?,
        &ctx,
    )
    .err()
    .expect("mismatched hypothetical args must fail");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);

    // Variadic aggregate called as a window function (packed and explicit VARIADIC) + deparse round-trip.
    for (sql, expected_expr) in [
        ("SELECT least_agg(1::int8, 2::int8) OVER ()", "least_agg(VARIADIC ARRAY[(1)::bigint, (2)::bigint]) OVER ()"),
        ("SELECT least_agg(VARIADIC ARRAY[1::int8, 2::int8]) OVER ()", "least_agg(VARIADIC ARRAY[(1)::bigint, (2)::bigint]) OVER ()"),
    ] {
        let BoundStatement::Query(q) = crate::bind(&crate::parse_one(sql)?, &ctx)?.statement else {
            panic!("expected query for {sql}");
        };
        let QueryBody::Select(sel) = &q.body else { panic!("expected select for {sql}") };
        let ExprKind::WindowFunc(wf) = &sel.target_list[0].expr.kind else {
            panic!("expected window func for {sql}");
        };
        assert!(wf.is_agg, "{sql}");
        assert!(wf.variadic, "{sql}");
        assert_eq!(wf.args.len(), 1, "{sql}");
        assert!(matches!(wf.args[0].kind, ExprKind::Array(_)), "{sql}");
        assert_eq!(sel.target_list[0].expr.ty.oid, oids::INT8, "{sql}");
        let deparsed = crate::deparse::query::deparse_viewdef(
            &env,
            &q,
            &[],
            crate::deparse::DeparseOptions::default(),
            &pgarbor_types::context::IoConfig::default(),
        )?;
        assert!(deparsed.contains(expected_expr), "expected {expected_expr:?} in {deparsed:?}");
    }
    Ok(())
}

#[test]
fn non_in_variadic_arg_mode_reports_distinct_error() -> Result<()> {
    use pgarbor_catalog::model::ext::AggregateDef;
    use pgarbor_catalog::model::{ArgMode, CatalogObject, ExtObject, FuncArg, FuncKind, FuncVolatility, Function as CatFunc};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    let (mut kv, env) = testing::bootstrapped()?;
    let ns = oids::PUBLIC_NAMESPACE;
    let mut bad_mode_oid = 0;
    let mut missing_def_oid = 0;
    let (_r, env) = testing::run(&mut kv, &env, |txn| {
        bad_mode_oid = txn.new_oid()?;
        txn.put(CatalogObject::Function(CatFunc {
            probin: None,
            oid: bad_mode_oid,
            name: "bad_mode_agg".to_string(),
            namespace: ns,
            owner: 10,
            kind: FuncKind::Aggregate,
            language: 12,
            args: vec![FuncArg { name: "x".to_string(), type_oid: oids::INT4, mode: ArgMode::Out, default: None }],
            ret: oids::INT4,
            retset: false,
            volatility: FuncVolatility::Immutable,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 1.0,
            rows: 0.0,
            body: "aggregate_dummy".to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        }))?;
        txn.put_ext(ExtObject::Aggregate(AggregateDef {
            fnoid: bad_mode_oid,
            kind: b'n',
            num_direct_args: 0,
            transfn: 0,
            finalfn: 0,
            combinefn: 0,
            serialfn: 0,
            deserialfn: 0,
            mtransfn: 0,
            minvtransfn: 0,
            mfinalfn: 0,
            finalextra: false,
            mfinalextra: false,
            finalmodify: b'r',
            mfinalmodify: b'r',
            sortop: 0,
            transtype: oids::INT4,
            transspace: 0,
            mtranstype: 0,
            mtransspace: 0,
            initval: None,
            minitval: None,
        }))?;
        missing_def_oid = txn.new_oid()?;
        txn.put(CatalogObject::Function(CatFunc {
            probin: None,
            oid: missing_def_oid,
            name: "missing_def_agg".to_string(),
            namespace: ns,
            owner: 10,
            kind: FuncKind::Aggregate,
            language: 12,
            args: vec![FuncArg { name: "x".to_string(), type_oid: oids::INT4, mode: ArgMode::In, default: None }],
            ret: oids::INT4,
            retset: false,
            volatility: FuncVolatility::Immutable,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 1.0,
            rows: 0.0,
            body: "aggregate_dummy".to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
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
    let src = crate::source::SourceMap::new("bad_mode_agg(1)");
    let mut b = Binder::new(&ctx, &src);
    let parsed = Parser::new(&PostgreSqlDialect {})
        .try_with_sql("bad_mode_agg(1)")
        .and_then(|mut p| p.parse_expr())
        .expect("test expression parses");
    let sqlparser::ast::Expr::Function(f) = parsed else {
        panic!("expected function call");
    };
    let ec = ExprCtx {
        clause: ExprClause::Other("SELECT"),
        aggs_ok: true,
        windows_ok: true,
        srf_ok: true,
        sublinks_ok: true,
        columns_ok: true,
    };
    let bad_resolved = ResolvedFunc {
        oid: bad_mode_oid,
        kind: ProcKind::Aggregate,
        coerce_to: vec![oids::INT4],
        arg_order: vec![0],
        nvariadic: 0,
        ndefaults_used: 0,
        ret: TypeId::INT4,
        retset: false,
    };
    let err = bind_aggregate(&mut b, &f, &bad_resolved, vec![BoundArg::new(int(1), None)], ec)
        .expect_err("non-IN/VARIADIC arg mode must return internal error");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(err.message, "aggregate function has non-IN/VARIADIC argument mode");

    let missing_resolved = ResolvedFunc { oid: missing_def_oid, ..bad_resolved };
    let err = bind_aggregate(&mut b, &f, &missing_resolved, vec![BoundArg::new(int(1), None)], ec)
        .expect_err("missing aggregate_def must return cache lookup error");
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(err.message, format!("cache lookup failed for aggregate {missing_def_oid}"));
    Ok(())
}
