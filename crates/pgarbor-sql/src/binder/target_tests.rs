use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::ir::{
    AccessNeeded, BoundQuery, BoundSelect, OutputColumn, QueryBody, RangeColumn, RangeEntry,
};
use crate::binder::scope::{QueryScope, ScopeKind};
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

fn parse_expr(sql: &str) -> Expr {
    Parser::new(&PostgreSqlDialect {}).try_with_sql(sql).unwrap().parse_expr().unwrap()
}

/// Output name of a stand-alone expression text (no catalog-dependent type rules).
fn colname(sql: &str) -> String {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "pgarbor".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    figure_colname(&mut b, &parse_expr(sql)).unwrap()
}

#[test]
fn names_of_column_references() {
    assert_eq!(colname("a"), "a");
    assert_eq!(colname("t.c"), "c");
    assert_eq!(colname("a[1]"), "a");
    assert_eq!(colname("(a)"), "a");
    assert_eq!(colname("a::text"), "a");
}

#[test]
fn names_of_functions_and_keyword_forms() {
    assert_eq!(colname("count(*)"), "count");
    assert_eq!(colname("coalesce(a, 1)"), "coalesce");
    assert_eq!(colname("greatest(1, 2)"), "greatest");
    assert_eq!(colname("least(1, 2)"), "least");
    assert_eq!(colname("nullif(a, 1)"), "nullif");
    assert_eq!(colname("grouping(a)"), "grouping");
    assert_eq!(colname("exists(select 1)"), "exists");
    assert_eq!(colname("array[1, 2]"), "array");
    assert_eq!(colname("extract(year from a)"), "extract");
    assert_eq!(colname("substring(a from 1)"), "substring");
    assert_eq!(colname("position('a' in b)"), "position");
    assert_eq!(colname("overlay(a placing 'x' from 1)"), "overlay");
    assert_eq!(colname("trim(a)"), "btrim");
    assert_eq!(colname("trim(leading 'x' from a)"), "ltrim");
    assert_eq!(colname("a at time zone 'UTC'"), "timezone");
}

#[test]
fn names_of_case_and_literals() {
    assert_eq!(colname("case when true then 1 end"), "case");
    assert_eq!(colname("case when true then 1 else a end"), "a");
    assert_eq!(colname("true"), "?column?");
    assert_eq!(colname("1 + 1"), "?column?");
    assert_eq!(colname("a is null"), "?column?");
    assert_eq!(colname("not a"), "?column?");
    assert_eq!(colname("1"), "?column?");
    assert_eq!(colname("'x'"), "?column?");
}

#[test]
fn names_of_scalar_subquery_use_first_output_column() {
    // Without a bound sub-select the AST fallback reads the first select item.
    assert_eq!(colname("(select a)"), "a");
    assert_eq!(colname("(select 1)"), "?column?");
}

#[test]
fn names_of_casts_use_type_names() {
    assert_eq!(colname("1::int"), "int4");
    assert_eq!(colname("'a'::text"), "text");
    assert_eq!(colname("null::int"), "int4");
    assert_eq!(colname("date '2020-01-01'"), "date");
    assert_eq!(colname("interval '1 day'"), "interval");
}

#[test]
fn origin_follows_subquery_output() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "pgarbor".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new("");
    let mut b = Binder::new(&ctx, &src);

    let inner = BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(BoundSelect::empty())),
        output: vec![OutputColumn {
            name: "a".to_string(),
            ty: TypeId::INT4,
            origin: Some(ColumnOrigin { table: 16400, attnum: 2 }),
        }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let mut scope_v = QueryScope::new(ScopeKind::Select);
    scope_v.range_table.push(RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(inner) },
        alias: "v".to_string(),
        columns: vec![RangeColumn { name: "a".to_string(), ty: TypeId::INT4, dropped: false, mark: Default::default() }],
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    });
    b.scopes.push(scope_v);

    let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    assert_eq!(origin_of(&b, &col).unwrap(), Some(ColumnOrigin { table: 16400, attnum: 2 }));
    assert_eq!(origin_of(&b, &BoundExpr::bool_const(true)).unwrap(), None);
}

#[test]
fn row_qualified_star_cross_database_includes_star() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let stmt = crate::parse_one("SELECT row(otherdb.s.t.*)").expect("parses");
    let err = crate::bind(&stmt, &ctx).expect_err("must reject cross-database reference");
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "cross-database references are not implemented: otherdb.s.t.*");
}

#[test]
fn qualified_star_allows_same_database_three_part_name() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let stmt = crate::parse_one("SELECT postgres.pg_catalog.pg_class.* FROM pg_catalog.pg_class")
        .expect("parses");
    assert!(crate::bind(&stmt, &ctx).is_ok(), "same-database 3-part star must succeed");
}
