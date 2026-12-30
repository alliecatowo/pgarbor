use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::binder::scope::{QueryScope, ScopeKind};
use crate::source::SourceMap;
use pgarbor_catalog::{testing, CatalogEnv};
use pgarbor_common::SqlState;
use pgarbor_types::context::IoConfig;
use pgarbor_types::oids;
use sqlparser::ast::{SetExpr, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

/// The first FROM factor of a single SELECT statement.
fn first_from(sql: &str) -> TableFactor {
    let stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL parses");
    match stmts.into_iter().next() {
        Some(Statement::Query(q)) => match *q.body {
            SetExpr::Select(sel) => sel.from.into_iter().next().expect("one FROM item").relation,
            _ => panic!("expected a plain SELECT"),
        },
        _ => panic!("expected a query"),
    }
}

/// Virtual system views (`information_schema.columns`) bind through their producer; their stored
/// definition (which uses `a.*` function arguments) is never expanded.
#[test]
fn virtual_system_view_binds_without_expansion() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let rel = env.resolve_relation(Some("information_schema"), "columns").expect("columns view");
    assert!(rel.is_virtual());
    let raw = crate::parser::parse("SELECT table_name FROM information_schema.columns").expect("parse");
    crate::binder::bind(&raw[0], &ctx_for(&env)).expect("binds");
}

fn ctx_for(env: &CatalogEnv) -> BindContext<'_> {
    BindContext {
        env,
        session: BindSession { database: "pgarbor".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    }
}

#[test]
fn lateral_hint_requires_an_eligible_from_reference() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);
    for (sql, expect_hint) in [
        ("SELECT * FROM (SELECT 1 AS x) a, (SELECT a.x) b", true),
        ("SELECT * FROM (SELECT 1 AS x) a JOIN (SELECT a.*) b ON true", true),
        ("SELECT * FROM (SELECT 1 AS x) a RIGHT JOIN (SELECT a.x) b ON true", false),
        ("SELECT * FROM (SELECT 1 AS x) a FULL JOIN LATERAL (SELECT a.x) b ON true", false),
        ("SELECT * FROM (SELECT 1 AS x) a, (SELECT missing.x) b", false),
        ("SELECT * FROM pg_catalog.pg_class, (SELECT wrong.pg_class.oid) b", true),
        ("SELECT * FROM pg_catalog.pg_class AS a, (SELECT pg_class.oid) b", true),
        ("SELECT * FROM (SELECT 1 AS x) a, (SELECT 2 AS y) b JOIN (SELECT 3 AS z) c ON a.x = c.z", false),
    ] {
        let raw = crate::parser::parse(sql).expect("parse");
        let Err(error) = crate::binder::bind(&raw[0], &ctx) else {
            panic!("{sql} must fail to bind");
        };
        let hint = "To reference that table, you must mark this subquery with LATERAL.";
        assert_eq!(error.hint.as_deref() == Some(hint), expect_hint, "{sql}: {error:?}");
        if expect_hint {
            assert_eq!(error.sqlstate, SqlState::UNDEFINED_TABLE);
            let table = if sql.contains("pg_class") { "pg_class" } else { "a" };
            assert_eq!(error.message, format!("invalid reference to FROM-clause entry for table \"{table}\""));
        }
    }
}

#[test]
fn lateral_derived_table_respects_join_side_visibility() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);
    for kind in ["LEFT", "RIGHT", "FULL"] {
        for rhs in [
            "LATERAL (SELECT a.x AS z) c",
            "((SELECT 2 AS y) b CROSS JOIN LATERAL (SELECT a.x + b.y AS z) c)",
        ] {
            let sql = format!("SELECT c.z FROM (SELECT 1 AS x) a {kind} JOIN {rhs} ON true");
            let raw = crate::parser::parse(&sql).expect("parse");
            let result = crate::binder::bind(&raw[0], &ctx);
            if kind == "LEFT" {
                assert!(result.is_ok(), "{sql} must bind");
            } else {
                let Err(error) = result else { panic!("{sql} cannot reference a across the join") };
                assert!(error.message.contains("table \"a\""), "{error:?}");
            }
        }
    }
}

#[test]
fn lateral_derived_table_can_reference_an_earlier_comma_item_inside_full_join() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let raw = crate::parser::parse(
        "SELECT c.z FROM (SELECT 1 AS x) a, (SELECT 2 AS y) b FULL JOIN LATERAL (SELECT a.x AS z) c ON true",
    )
    .expect("parse");
    assert!(crate::binder::bind(&raw[0], &ctx_for(&env)).is_ok());
}

fn col(name: &str) -> RangeColumn {
    RangeColumn { name: name.to_string(), ty: TypeId::of(oids::INT4), dropped: false, mark: Default::default() }
}

fn dropped(name: &str) -> RangeColumn {
    RangeColumn { name: name.to_string(), ty: TypeId::of(oids::INT4), dropped: true, mark: Default::default() }
}

fn entry_with(columns: Vec<RangeColumn>) -> RangeEntry {
    RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality: false },
        alias: "t".to_string(),
        columns,
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    }
}

#[test]
fn column_alias_list_skips_dropped_slots() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);
    let src = SourceMap::new("");
    let mut b = Binder::new(&ctx, &src);
    let mut entry = entry_with(vec![dropped("gone"), col("c1"), col("c2")]);
    let alias = match first_from("SELECT * FROM t AS t(x, y)") {
        TableFactor::Table { alias: Some(a), .. } => a,
        _ => panic!("expected aliased table"),
    };
    apply_column_aliases(&mut b, &mut entry, &alias).expect("aliases apply");
    let names: Vec<&str> = entry.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["gone", "x", "y"]);
}

#[test]
fn too_many_column_aliases_is_42p10() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);
    let src = SourceMap::new("");
    let mut b = Binder::new(&ctx, &src);
    let mut entry = entry_with(vec![dropped("gone"), col("c1"), col("c2")]);
    let alias = match first_from("SELECT * FROM t AS t(x, y, z)") {
        TableFactor::Table { alias: Some(a), .. } => a,
        _ => panic!("expected aliased table"),
    };
    let e = apply_column_aliases(&mut b, &mut entry, &alias).expect_err("too many aliases");
    assert_eq!(e.sqlstate, SqlState::INVALID_COLUMN_REFERENCE);
    assert_eq!(e.message, "table \"t\" has 2 columns available but 3 columns specified");
}

#[test]
fn missing_relation_is_42p01_at_name() {
    let sql = "SELECT * FROM nope";
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    let tf = first_from(sql);
    let e = bind_table_factor(&mut b, &tf, true).expect_err("nope does not exist");
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_TABLE);
    assert_eq!(e.message, "relation \"nope\" does not exist");
    assert_eq!(e.position, Some(15));
}

#[test]
fn catalog_relation_entry_names_schema_and_relation() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let rel = env.resolve_relation(Some("pg_catalog"), "pg_class").expect("pg_class exists");
    let ctx = ctx_for(&env);
    let src = SourceMap::new("");
    let b = Binder::new(&ctx, &src);
    let entry = relation_range_entry(&b, rel, None, false).expect("entry builds");
    assert_eq!(entry.alias, "pg_class");
    assert!(!entry.columns.is_empty());
    match &entry.kind {
        RangeKind::Relation { schema, name, .. } => {
            assert_eq!(schema.as_str(), "pg_catalog");
            assert_eq!(name.as_str(), "pg_class");
        }
        other => panic!("expected a relation entry, got {other:?}"),
    }
}

#[test]
fn aliased_relation_registers_range_entry_and_namespace() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);
    let sql = "SELECT * FROM pg_catalog.pg_class AS c";
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    b.scopes.push(QueryScope::new(ScopeKind::Select));
    let tf = first_from(sql);
    let item = bind_table_factor(&mut b, &tf, true).expect("binds");
    assert_eq!(item, FromItem::Range(1));
    assert_eq!(b.scope().expect("scope").range_table[0].alias, "c");
}

#[test]
fn scalar_set_returning_function_is_named_after_alias() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);
    let sql = "SELECT * FROM generate_series(1, 3) g";
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    b.scopes.push(QueryScope::new(ScopeKind::Select));
    let tf = first_from(sql);
    bind_table_factor(&mut b, &tf, true).expect("binds");
    let entry = &b.scope().expect("scope").range_table[0];
    assert_eq!(entry.columns.len(), 1);
    assert_eq!(entry.columns[0].name, "g");
    assert_eq!(entry.columns[0].ty, TypeId::of(oids::INT4));
}

#[test]
fn nested_join_defers_outer_alias_conflict_for_lateral_ambiguity() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);

    for sql in [
        "SELECT * FROM pg_catalog.pg_class x CROSS JOIN (pg_catalog.pg_type x CROSS JOIN LATERAL (SELECT x.oid) ss)",
        "SELECT * FROM pg_catalog.pg_class x, (pg_catalog.pg_type x CROSS JOIN LATERAL (SELECT x.oid) ss)",
    ] {
        let raw = crate::parser::parse_one(sql).expect("parse");
        let err = crate::binder::bind(&raw, &ctx).expect_err("ambiguous x");
        assert_eq!(err.sqlstate.code(), "42P09", "{sql}: {err:?}");
        assert_eq!(err.message, "table reference \"x\" is ambiguous", "{sql}");
        assert!(err.position.is_some(), "{sql}: expected position");
    }

    for sql in [
        "SELECT * FROM pg_catalog.pg_class x CROSS JOIN (pg_catalog.pg_type x CROSS JOIN pg_catalog.pg_proc y)",
        "SELECT * FROM pg_catalog.pg_class x, (pg_catalog.pg_type x CROSS JOIN pg_catalog.pg_proc y)",
    ] {
        let raw = crate::parser::parse_one(sql).expect("parse");
        let err = crate::binder::bind(&raw, &ctx).expect_err("duplicate x");
        assert_eq!(err.sqlstate, SqlState::DUPLICATE_ALIAS, "{sql}: {err:?}");
        assert_eq!(err.message, "table name \"x\" specified more than once", "{sql}");
    }
}

#[test]
fn tablesample_allows_system_catalog_tables_but_rejects_system_views() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = ctx_for(&env);

    let raw = crate::parser::parse_one("SELECT * FROM pg_class TABLESAMPLE SYSTEM(10)").expect("parse");
    crate::binder::bind(&raw, &ctx).expect("pg_class TABLESAMPLE binds");

    let raw = crate::parser::parse_one("SELECT * FROM pg_tables TABLESAMPLE SYSTEM(10)").expect("parse");
    let err = crate::binder::bind(&raw, &ctx).expect_err("pg_tables TABLESAMPLE rejected");
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "TABLESAMPLE clause can only be applied to tables and materialized views");
}
