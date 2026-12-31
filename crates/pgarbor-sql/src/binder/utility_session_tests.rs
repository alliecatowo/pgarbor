use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

fn parse_one(sql: &str) -> Statement {
    let mut v = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL must parse");
    v.remove(0)
}

/// Run `f` with a binder over a bootstrapped catalog (these statements never read it).
fn with_binder<R>(sql: &str, f: impl FnOnce(&mut Binder) -> R) -> Result<R> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    Ok(f(&mut b))
}

fn run(sql: &str, f: fn(&mut Binder, &Statement) -> Result<BoundStatement>) -> Result<BoundStatement> {
    let stmt = parse_one(sql);
    with_binder(sql, |b| f(b, &stmt))?
}

fn txn(s: TransactionStmt) -> BoundStatement {
    BoundStatement::Transaction(s)
}

#[test]
fn begin_isolation_and_access_mode() {
    let got = run("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY", bind_transaction).expect("binds");
    let want = txn(TransactionStmt::Begin(TxnModes {
        isolation: Some(IsolationLevel::Serializable),
        read_only: Some(true),
        deferrable: None,
    }));
    assert_eq!(got, want);
}

#[test]
fn commit_and_chain() {
    let got = run("COMMIT AND CHAIN", bind_transaction).expect("binds");
    assert_eq!(got, txn(TransactionStmt::Commit { chain: true }));
}

#[test]
fn rollback_to_savepoint_folds_name() {
    let got = run("ROLLBACK TO SAVEPOINT s", bind_transaction).expect("binds");
    assert_eq!(got, txn(TransactionStmt::RollbackToSavepoint("s".to_string())));
}

#[test]
fn savepoint_and_release() {
    let got = run("SAVEPOINT sp1", bind_transaction).expect("binds");
    assert_eq!(got, txn(TransactionStmt::Savepoint("sp1".to_string())));
    let got = run("RELEASE SAVEPOINT sp1", bind_transaction).expect("binds");
    assert_eq!(got, txn(TransactionStmt::ReleaseSavepoint("sp1".to_string())));
}

#[test]
fn begin_non_pg_modifier_is_syntax_error() {
    // sqlparser's PostgreSQL dialect rejects the SQLite-style modifier while parsing, before the
    // binder sees it. PG answers 42601 as well ("syntax error at or near \"DEFERRED\""), so the
    // check is end-to-end through the parser.
    let err = crate::parser::parse("BEGIN DEFERRED").err().expect("must fail");
    assert_eq!(err.sqlstate.code(), "42601");
}

#[test]
fn set_search_path_list() {
    let got = run("SET search_path = public, \"X\"", bind_set).expect("binds");
    let want = BoundStatement::Set(SetStmt {
        scope: SetScope::Session,
        name: "search_path".to_string(),
        value: SetValue::Values(vec!["public".to_string(), "X".to_string()]),
    });
    assert_eq!(got, want);
}

#[test]
fn set_time_zone_string() {
    let got = run("SET TIME ZONE 'UTC'", bind_set).expect("binds");
    let want = BoundStatement::Set(SetStmt {
        scope: SetScope::Session,
        name: "timezone".to_string(),
        value: SetValue::Values(vec!["UTC".to_string()]),
    });
    assert_eq!(got, want);
}

#[test]
fn set_local_number() {
    let got = run("SET LOCAL x = 1", bind_set).expect("binds");
    let want = BoundStatement::Set(SetStmt {
        scope: SetScope::Local,
        name: "x".to_string(),
        value: SetValue::Values(vec!["1".to_string()]),
    });
    assert_eq!(got, want);
}

#[test]
fn set_session_authorization_default_and_role_none() {
    let got = run("SET SESSION AUTHORIZATION DEFAULT", bind_set).expect("binds");
    assert_eq!(got, BoundStatement::SetSessionAuthorization { user: None, local: false });
    let got = run("SET ROLE NONE", bind_set).expect("binds");
    assert_eq!(got, BoundStatement::SetRole { role: None, local: false });
}

#[test]
fn reset_role_and_all() {
    let got = run("RESET ROLE", bind_set).expect("binds");
    assert_eq!(got, BoundStatement::Reset(Some("role".to_string())));
    let got = run("RESET ALL", bind_set).expect("binds");
    assert_eq!(got, BoundStatement::Reset(None));
}

#[test]
fn set_transaction_snapshot_binds_the_identifier() {
    let got = run("SET TRANSACTION SNAPSHOT '00000003-0000001B-1'", bind_set).expect("binds");
    let want = TransactionStmt::ImportSnapshot("00000003-0000001B-1".to_string());
    assert_eq!(got, BoundStatement::Transaction(want));
}

#[test]
fn show_all_and_time_zone() {
    let got = run("SHOW ALL", bind_show).expect("binds");
    assert_eq!(got, BoundStatement::Show(None));
    let got = run("SHOW TIME ZONE", bind_show).expect("binds");
    assert_eq!(got, BoundStatement::Show(Some("timezone".to_string())));
}

#[test]
fn discard_all() {
    let got = run("DISCARD ALL", bind_discard).expect("binds");
    assert_eq!(got, BoundStatement::Discard(DiscardKind::All));
}

#[test]
fn set_constraints_keeps_names_for_the_executor() {
    let got = with_binder("SET CONSTRAINTS ALL DEFERRED", |b| bind_set_constraints(b, None, true))
        .expect("context builds")
        .expect("binds");
    assert_eq!(got, BoundStatement::SetConstraints(ConstraintsSet { names: None, deferred: true }));
    let name = ObjectName::from(vec![Ident::new("S"), Ident::new("c")]);
    let got = with_binder("SET CONSTRAINTS S.c IMMEDIATE", |b| bind_set_constraints(b, Some(&[name.clone()]), false))
        .expect("context builds")
        .expect("binds");
    let BoundStatement::SetConstraints(ConstraintsSet { names: Some(names), deferred: false }) = got else {
        panic!("unexpected statement");
    };
    assert_eq!(names.iter().map(|n| n.display()).collect::<Vec<_>>(), ["s.c"]);
}

#[test]
fn set_time_zone_interval_precision_warns_and_clamps() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let raw = crate::parse_one("SET TIME ZONE INTERVAL(40000) '01:00'").expect("parses");
    let out = crate::bind(&raw, &ctx).expect("binds");
    assert_eq!(
        out.statement,
        BoundStatement::Set(SetStmt {
            scope: SetScope::Session,
            name: "timezone".to_string(),
            value: SetValue::Values(vec!["INTERVAL '01:00:00'".to_string()]),
        })
    );
    assert_eq!(out.notices.len(), 1);
    assert_eq!(out.notices[0].severity, pgarbor_common::Severity::Warning);
    assert_eq!(out.notices[0].sqlstate, pgarbor_common::SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(out.notices[0].message, "INTERVAL(40000) precision reduced to maximum allowed, 6");

    let err = crate::parse_one("SET TIME ZONE INTERVAL(-1) '01:00'").unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR);

    let raw_cast = crate::parse_one("SET TIME ZONE CAST('01:00' AS INTERVAL(0))").expect("parses");
    let err = crate::bind(&raw_cast, &ctx).unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR);
}

#[test]
fn set_time_zone_bad_arg_reports_at_or_near() {
    let err = run("SET TIME ZONE -'abc'", bind_set).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"'abc'\"");
    assert_eq!(err.position, Some(16));
    let err = run("SET TIME ZONE -'a''b'", bind_set).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"'a''b'\"");
    assert_eq!(err.position, Some(16));
    let err = run("SET TIME ZONE 1 + 2", bind_set).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"+\"");
    assert_eq!(err.position, Some(17));
    let err = run("SET TIME ZONE -foo", bind_set).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"foo\"");
    assert_eq!(err.position, Some(16));
}
