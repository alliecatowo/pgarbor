use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use pgarbor_types::oids;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

fn parse(sql: &str) -> Expr {
    Parser::new(&PostgreSqlDialect {})
        .try_with_sql(sql)
        .and_then(|mut p| p.parse_expr())
        .expect("test expression parses")
}

/// Run `f` with a binder over an empty bootstrapped catalog; `f` gets the parsed `sql`.
fn with_binder<T>(sql: &str, f: impl FnOnce(&mut Binder, &Expr) -> T) -> T {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let expr = parse(sql);
    let mut b = Binder::new(&ctx, &src);
    f(&mut b, &expr)
}

#[test]
fn failed_cast_of_a_typed_literal_points_at_cast() {
    // PG reports 42846 at the CAST keyword, whatever the operand's type name looks like.
    for sql in ["CAST(time with time zone '01:02-08' AS interval)", "CAST(interval '02:03' AS time with time zone)"] {
        with_binder(sql, |b, expr| {
            let err = bind_expr(b, expr, ExprCtx::select_list()).err().expect("no cast pathway");
            assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE, "{sql}");
            assert_eq!(err.position, Some(1), "{sql}");
        });
    }
}

#[test]
fn unsupported_variants_are_rejected() {
    with_binder("1", |b, _| {
        let prior = Expr::Prior(Box::new(parse("a")));
        let err = bind_expr(b, &prior, ExprCtx::select_list()).err().expect("PRIOR is rejected");
        assert!(err.sqlstate == SqlState::SYNTAX_ERROR);

        let named = Expr::Named { expr: Box::new(parse("1")), name: Ident::new("x") };
        let err = bind_expr(b, &named, ExprCtx::select_list()).err().expect("named arg is rejected");
        assert!(err.sqlstate == SqlState::SYNTAX_ERROR);

        let sets = Expr::GroupingSets(Vec::new());
        let err = bind_expr(b, &sets, ExprCtx::select_list()).err().expect("grouping sets are rejected");
        assert!(err.sqlstate == SqlState::SYNTAX_ERROR);
    });
}

#[test]
fn system_column_clause_errors_match_pg() {
    use pgarbor_types::TypeId;
    let xmin = || BoundExpr::column(0, 1, super::super::scope::system_attnum("xmin").unwrap(), TypeId::of(pgarbor_types::oids::XID));
    let check = reject_stored_system_column(ExprCtx::check(), xmin(), Some(32)).unwrap_err();
    assert!(check.sqlstate == SqlState::INVALID_COLUMN_REFERENCE);
    assert_eq!(check.message, "system column \"xmin\" reference in check constraint is invalid");
    assert_eq!(check.position, Some(32));
    let generated = reject_stored_system_column(ExprCtx::generated(), xmin(), Some(54)).unwrap_err();
    assert!(generated.sqlstate == SqlState::INVALID_COLUMN_REFERENCE);
    assert_eq!(generated.message, "cannot use system column \"xmin\" in column generation expression");
    assert_eq!(generated.position, Some(54));
    assert!(reject_stored_system_column(ExprCtx::where_(), xmin(), Some(8)).is_ok());
}

#[test]
fn column_reference_in_default_is_rejected() {
    with_binder("a", |b, _| {
        let parts = [Ident::new("a")];
        let err = bind_column_ref(b, &parts, Some(1), ExprCtx::column_default()).err().expect("rejected");
        assert!(err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "cannot use column reference in DEFAULT expression");
    });
}

#[test]
fn operator_positions_follow_source_text() {
    let src = SourceMap::new("a + b");
    match parse("a + b") {
        Expr::BinaryOp { left, .. } => assert_eq!(binary_op_pos(&src, &left), Some(3)),
        _ => unreachable!("test input is a binary operation"),
    }

    let src = SourceMap::new("(a)+b");
    match parse("(a)+b") {
        Expr::BinaryOp { left, .. } => assert_eq!(binary_op_pos(&src, &left), Some(4)),
        _ => unreachable!("test input is a binary operation"),
    }

    let src = SourceMap::new("NOT x");
    match parse("NOT x") {
        Expr::UnaryOp { expr, .. } => assert_eq!(unary_op_pos(&src, &expr), Some(1)),
        _ => unreachable!("test input is a unary operation"),
    }
}

#[test]
fn in_subquery_position_is_the_in_keyword() {
    for (sql, want) in [("id IN (SELECT 1)", 4), ("id NOT IN (SELECT 1)", 4), ("id::int IN (SELECT 1)", 9)] {
        let src = SourceMap::new(sql);
        match parse(sql) {
            Expr::InSubquery { expr, negated, .. } => {
                assert_eq!(in_keyword_pos(&src, &expr, negated), Some(want), "{sql}")
            }
            _ => unreachable!("test input is an IN subquery"),
        }
    }
}

#[test]
fn uuid_cast_and_operator_diagnostics_use_postgres_positions() {
    for (sql, code, position) in [
        ("123::uuid", "42846", 4),
        ("(123)\n ::uuid", "42846", 8),
        ("'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid = 1", "42883", 46),
        ("'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid + 1", "42883", 46),
        ("'nope'::uuid", "22P02", 1),
    ] {
        with_binder(sql, |b, e| {
            let err = bind_expr(b, e, ExprCtx::select_list()).unwrap_err();
            assert_eq!(err.sqlstate.code(), code, "{sql}");
            assert_eq!(err.position, Some(position), "{sql}");
        });
    }
}

#[test]
fn cast_type_position_follows_double_colon() {
    let src = SourceMap::new("1 :: int");
    match parse("1 :: int") {
        Expr::Cast { expr, .. } => assert_eq!(type_pos_after(&src, &expr), Some(6)),
        _ => unreachable!("test input is a cast"),
    }
}

#[test]
fn nested_literal_is_int4() {
    with_binder("(1)", |b, e| {
        let out = bind_expr(b, e, ExprCtx::select_list()).expect("binds");
        assert_eq!(out.ty.oid, oids::INT4);
    });
}

#[test]
fn unknown_literal_cast_to_bigint() {
    with_binder("('1')::bigint", |b, e| {
        let out = bind_expr(b, e, ExprCtx::select_list()).expect("binds");
        assert_eq!(out.ty.oid, oids::INT8);
    });
}

#[test]
fn unknown_cast_type_is_42704() {
    with_binder("1::notatype", |b, e| {
        let err = bind_expr(b, e, ExprCtx::select_list()).err().expect("rejected");
        assert!(err.sqlstate == SqlState::UNDEFINED_OBJECT);
    });
}

#[test]
fn three_part_name_without_relation_is_42p01() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let statement = crate::parser::parse_one("select a.b.c").expect("parses");
    let err = crate::binder::dispatch::bind_statement(&statement, &ctx).err().expect("rejected");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_TABLE);
    assert_eq!(err.message, "missing FROM-clause entry for table \"b\"");
}

#[test]
fn update_delete_lateral_target_reference_matches_pg18() {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::relation::Persistence;
    use pgarbor_catalog::model::RelKind;
    use pgarbor_types::TypeId;

    let (mut kv, env) = testing::bootstrapped().expect("bootstrap catalog");
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "xx1".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x1", TypeId::INT4), ColumnSpec::new("x2", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "int4_tbl".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("f1", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        Ok(())
    })
    .expect("tables created");

    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };

    for (sql, alias) in [
        ("update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = x1) ss", "xx1"),
        ("update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = xx1.x1) ss", "xx1"),
        ("update xx1 set x2 = f1 from lateral (select * from int4_tbl where f1 = (select x1)) ss", "xx1"),
        ("update xx1 set x2 = f1 from lateral (select * from (select x1) s) ss", "xx1"),
        ("update xx1 as u set x2 = f1 from lateral (select * from int4_tbl where f1 = x1) ss", "u"),
        ("delete from xx1 using lateral (select * from int4_tbl where f1 = x1) ss", "xx1"),
        ("delete from xx1 using lateral (select * from int4_tbl where f1 = xx1.x1) ss", "xx1"),
    ] {
        let stmt = crate::parser::parse_one(sql).expect("parses");
        let err = crate::binder::dispatch::bind_statement(&stmt, &ctx).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::INVALID_COLUMN_REFERENCE, "{sql}: {err:?}");
        assert_eq!(
            err.message,
            format!("invalid reference to FROM-clause entry for table \"{alias}\""),
            "{sql}"
        );
        assert_eq!(
            err.hint.as_deref(),
            Some(format!("There is an entry for table \"{alias}\", but it cannot be referenced from this part of the query.").as_str()),
            "{sql}"
        );
        assert!(err.detail.is_none(), "{sql}: unexpected detail {:?}", err.detail);
        assert!(err.position.is_some(), "{sql}: expected position");
    }

    // Non-LATERAL subqueries keep PG's DETAIL message instead of LATERAL's HINT.
    let non_lat = crate::parser::parse_one("update xx1 set x2 = f1 from (select * from int4_tbl where f1 = x1) ss").expect("parses");
    let err = crate::binder::dispatch::bind_statement(&non_lat, &ctx).expect_err("must fail");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(err.message, "column \"x1\" does not exist");
    assert_eq!(
        err.detail.as_deref(),
        Some("There is a column named \"x1\" in table \"xx1\", but it cannot be referenced from this part of the query.")
    );
    assert!(err.hint.is_none());

    let non_lat_qual = crate::parser::parse_one("update xx1 set x2 = f1 from (select * from int4_tbl where f1 = xx1.x1) ss").expect("parses");
    let err = crate::binder::dispatch::bind_statement(&non_lat_qual, &ctx).expect_err("must fail");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_TABLE);
    assert_eq!(err.message, "invalid reference to FROM-clause entry for table \"xx1\"");
    assert_eq!(
        err.detail.as_deref(),
        Some("There is an entry for table \"xx1\", but it cannot be referenced from this part of the query.")
    );
    assert!(err.hint.is_none());

    // Nested LATERAL inside non-LATERAL must NOT leak target lateral visibility.
    let nested_non_lat = crate::parser::parse_one("update xx1 set x2 = f1 from (select * from int4_tbl, lateral (select x1) s) ss").expect("parses");
    let err = crate::binder::dispatch::bind_statement(&nested_non_lat, &ctx).expect_err("must fail");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(err.message, "column \"x1\" does not exist");
}

#[test]
fn prefixed_string_escapes_embedded_single_quotes() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = crate::source::SourceMap::new("");
    let mut b = Binder::new(&ctx, &src);
    let prefixed = Expr::Prefixed {
        prefix: Ident::new("z"),
        value: Box::new(Expr::Value(sqlparser::ast::Value::SingleQuotedString("it's".to_string()).into())),
    };
    let err = bind_expr(&mut b, &prefixed, ExprCtx::select_list()).expect_err("must reject prefixed string");
    assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(err.message, "syntax error at or near \"'it''s'\"");
}
