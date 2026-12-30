use super::*;
use crate::binder::context::{BindContext, BindSession};
use pgarbor_catalog::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableExtra, CreateTableSpec};
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_catalog::{testing, CatalogEnv};
use pgarbor_types::context::IoConfig;
use pgarbor_types::{oids, TypeId};

fn env_with_table(name: &str) -> CatalogEnv {
    let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
    let spec = CreateTableSpec {
        namespace: PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::of(oids::INT4))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: CreateTableExtra::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ())).expect("create table");
    env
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
fn invalid_rule_action_helper_reports_42601() {
    let blank = "   \n  ";
    let blank_err = invalid_rule_action(blank, &crate::source::SourceMap::new(blank));
    assert_eq!(blank_err.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(blank_err.message, "syntax error at end of input");

    let comment_only = "  -- just a comment\n";
    let comment_err = invalid_rule_action(comment_only, &crate::source::SourceMap::new(comment_only));
    assert_eq!(comment_err.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(comment_err.message, "syntax error at end of input");

    let padded = "   TRUNCATE t";
    let err = invalid_rule_action(padded, &crate::source::SourceMap::new(padded));
    assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(err.message, "syntax error at or near \"TRUNCATE\"");
    assert_eq!(err.position, Some(4));
}

#[test]
fn illegal_rule_actions_return_syntax_error() {
    let env = env_with_table("r_tbl");
    let ctx = ctx_for(&env);
    let rel = env.resolve_relation(Some("public"), "r_tbl").expect("r_tbl").clone();
    for (action, first_tok) in [
        ("CREATE TABLE other (x int)", "CREATE"),
        ("TRUNCATE r_tbl", "TRUNCATE"),
        ("MERGE INTO r_tbl USING r_tbl s ON r_tbl.a = s.a WHEN MATCHED THEN DELETE", "MERGE"),
        ("CHECKPOINT", "CHECKPOINT"),
    ] {
        let Err(err) = bind_action(&ctx, &rel, action, true) else {
            panic!("{action} must be rejected as a rule action");
        };
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{action}: {err:?}");
        assert_eq!(err.message, format!("syntax error at or near \"{first_tok}\""), "{action}: {err:?}");
    }
    // Also verify through full CREATE RULE parsing/binding (parser rejects non-RuleActionStmt with 42601).
    for (sql, first_tok) in [
        ("CREATE RULE bad1 AS ON INSERT TO r_tbl DO CREATE TABLE other (x int)", "CREATE"),
        ("CREATE RULE bad2 AS ON INSERT TO r_tbl DO TRUNCATE r_tbl", "TRUNCATE"),
        ("CREATE RULE bad3 AS ON INSERT TO r_tbl DO MERGE INTO r_tbl USING r_tbl s ON r_tbl.a = s.a WHEN MATCHED THEN DELETE", "MERGE"),
    ] {
        let err = parser::parse_one(sql).and_then(|raw| crate::binder::bind(&raw, &ctx)).expect_err("must fail with 42601");
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{sql}: {err:?}");
        assert_eq!(err.message, format!("syntax error at or near \"{first_tok}\""), "{sql}: {err:?}");
    }
}

#[test]
fn legal_rule_actions_still_bind() {
    let env = env_with_table("r_tbl");
    let ctx = ctx_for(&env);
    let rel = env.resolve_relation(Some("public"), "r_tbl").expect("r_tbl").clone();
    for action in [
        "SELECT 1",
        "INSERT INTO r_tbl (a) VALUES (new.a)",
        "UPDATE r_tbl SET a = new.a WHERE a = old.a",
        "DELETE FROM r_tbl WHERE a = old.a",
        "NOTIFY ch, 'ok'",
    ] {
        assert!(bind_action(&ctx, &rel, action, true).is_ok(), "{action} must bind");
    }
}
