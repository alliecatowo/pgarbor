use super::*;
use crate::binder::bind;
use crate::binder::context::{BindContext, BindSession};
use crate::parser::parse;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;

/// Parse and bind one statement against a bootstrapped catalog with the default search path.
fn bind_sql(sql: &str) -> Result<BoundStatement> {
    let (_kv, env) = testing::bootstrapped()?;
    let stmts = parse(sql)?;
    let raw = stmts.first().ok_or_else(|| PgError::internal("test statement missing"))?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    Ok(bind(raw, &ctx)?.statement)
}

fn error_state(sql: &str) -> Option<SqlState> {
    match bind_sql(sql) {
        Err(e) => Some(e.sqlstate),
        Ok(_) => None,
    }
}

#[test]
fn parse_bool_accepts_pg_spellings() {
    assert_eq!(parse_pg_bool("true"), Some(true));
    assert_eq!(parse_pg_bool("TR"), Some(true));
    assert_eq!(parse_pg_bool("yes"), Some(true));
    assert_eq!(parse_pg_bool("on"), Some(true));
    assert_eq!(parse_pg_bool("0"), Some(false));
    assert_eq!(parse_pg_bool("f"), Some(false));
    assert_eq!(parse_pg_bool("off"), Some(false));
    assert_eq!(parse_pg_bool("o"), None);
    assert_eq!(parse_pg_bool("maybe"), None);
    assert_eq!(parse_pg_bool(""), None);
}

#[test]
fn or_replace_materialized_view_is_syntax_error() {
    assert_eq!(
        error_state("create or replace materialized view m as select 1"),
        Some(SqlState::SYNTAX_ERROR)
    );
}

#[test]
fn refresh_of_unknown_relation_is_42p01() {
    assert_eq!(
        error_state("refresh materialized view no_such_matview"),
        Some(SqlState::UNDEFINED_TABLE)
    );
}

#[test]
fn view_parameter_is_42p02() {
    assert_eq!(error_state("create view v as select $1"), Some(SqlState::UNDEFINED_PARAMETER));
}

#[test]
fn view_column_list_renames_and_checks_count() {
    match bind_sql("create view v(x, y) as select 1, 2") {
        Ok(BoundStatement::CreateView(v)) => {
            let names: Vec<&str> = v.spec.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, vec!["x", "y"]);
        }
        _ => panic!("expected CREATE VIEW"),
    }
    match bind_sql("create view v(x) as select 1, 2") {
        Ok(BoundStatement::CreateView(v)) => {
            let names: Vec<&str> = v.spec.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, vec!["x", "?column?"]);
        }
        _ => panic!("expected CREATE VIEW"),
    }
    assert_eq!(
        error_state("create view v(x, y) as select 1"),
        Some(SqlState::SYNTAX_ERROR)
    );
}

#[test]
fn unknown_output_column_resolves_to_text() {
    match bind_sql("create view v as select 'a'") {
        Ok(BoundStatement::CreateView(v)) => {
            assert_eq!(v.spec.columns[0].type_id, TypeId::TEXT);
        }
        _ => panic!("expected CREATE VIEW"),
    }
}

#[test]
fn materialized_view_with_no_data_is_not_populated() {
    match bind_sql("create materialized view m as select 1 with no data") {
        Ok(BoundStatement::CreateView(v)) => {
            assert!(v.spec.materialized);
            assert!(!v.spec.populated);
        }
        _ => panic!("expected CREATE MATERIALIZED VIEW"),
    }
}

#[test]
fn excess_view_column_names_have_distinct_diagnostics() {
    let regular = bind_sql("create view v(a, b) as select 1").unwrap_err();
    assert_eq!(regular.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(regular.message, "CREATE VIEW specifies more column names than columns");

    let materialized = bind_sql("create materialized view m(a, b) as select 1").unwrap_err();
    assert_eq!(materialized.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(materialized.message, "too many column names were specified");
}

#[test]
fn materialized_view_column_list_errors() {
    for (sql, state, message) in [
        // Count validation precedes duplicate output name validation.
        ("create materialized view m(a, b, c) as select 1 as x, 2 as x",
         SqlState::SYNTAX_ERROR, "too many column names were specified"),
        ("create materialized view m(a, b) as select 1 with no data",
         SqlState::SYNTAX_ERROR, "too many column names were specified"),
        ("create materialized view m(a, a) as select 1, 2",
         SqlState::DUPLICATE_COLUMN, "column \"a\" specified more than once"),
        ("create materialized view m as select 1 as x, 2 as x",
         SqlState::DUPLICATE_COLUMN, "column \"x\" specified more than once"),
        ("create materialized view m(y) as select 1 as x, 2 as y",
         SqlState::DUPLICATE_COLUMN, "column \"y\" specified more than once"),
    ] {
        let error = bind_sql(sql).unwrap_err();
        assert_eq!(error.sqlstate, state, "{sql}");
        assert_eq!(error.message, message, "{sql}");
    }
}

#[test]
fn materialized_view_column_lists_preserve_remaining_names() {
    for (sql, expected) in [
        ("create materialized view m(a, b) as select 1 as x, 2 as x", vec!["a", "b"]),
        ("create materialized view m(a) as select 1 as x, 2 as y", vec!["a", "y"]),
        ("create materialized view m as select 1 as x, 2 as y", vec!["x", "y"]),
    ] {
        match bind_sql(sql) {
            Ok(BoundStatement::CreateView(v)) => {
                assert!(v.spec.materialized);
                let names: Vec<&str> = v.spec.columns.iter().map(|c| c.name.as_str()).collect();
                assert_eq!(names, expected, "{sql}");
            }
            result => panic!("expected CREATE MATERIALIZED VIEW for {sql}: {result:?}"),
        }
    }
}
