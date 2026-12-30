use super::super::context::{BindContext, BindSession};
use super::*;
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use crate::extra_stmt::ExtraStatement;
use crate::parser::{parse, Parsed};

/// Parse one statement with PGArbor's own parser (the one the server uses).
fn parse_one(sql: &str) -> Parsed {
    let mut stmts = parse(sql).expect("test SQL parses");
    stmts.remove(0).parsed
}

/// The option list of a `CREATE SEQUENCE`, as the numeric binder sees it (`AS` / `OWNED BY` left out).
fn sequence_options(sql: &str) -> Vec<AstSequenceOption> {
    let Parsed::Extra(ExtraStatement::CreateSequence { options, .. }) = parse_one(sql) else {
        panic!("not a CREATE SEQUENCE: {sql}");
    };
    options
        .iter()
        .filter_map(|o| match o {
            SequenceOptionAst::IncrementBy(t) => Some(AstSequenceOption::IncrementBy(number_expr(t), true)),
            SequenceOptionAst::MinValue(v) => Some(AstSequenceOption::MinValue(v.as_deref().map(number_expr))),
            SequenceOptionAst::MaxValue(v) => Some(AstSequenceOption::MaxValue(v.as_deref().map(number_expr))),
            SequenceOptionAst::StartWith(t) => Some(AstSequenceOption::StartWith(number_expr(t), true)),
            SequenceOptionAst::Cache(t) => Some(AstSequenceOption::Cache(number_expr(t))),
            SequenceOptionAst::Cycle(c) => Some(AstSequenceOption::Cycle(*c)),
            _ => None,
        })
        .collect()
}

/// Run `f` with a binder over the bootstrapped catalog (search path pg_catalog, public).
fn with_binder<T>(f: impl FnOnce(&mut Binder) -> T) -> T {
    with_binder_on("", f)
}

/// [`with_binder`] over the source text `sql`, so error positions resolve against it.
fn with_binder_on<T>(sql: &str, f: impl FnOnce(&mut Binder) -> T) -> T {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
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
    f(&mut b)
}

use crate::ext_stmt::{CreateTypeBody, ExtStmt};

/// Bind one DDL statement of the families this file owns.
fn bind_sql(sql: &str) -> Result<BoundStatement> {
    let parsed = parse_one(sql);
    with_binder_on(sql, |b| match &parsed {
        Parsed::Extra(ExtraStatement::CreateSequence { temporary, unlogged, if_not_exists, name, options }) => {
            bind_create_sequence(b, *temporary, *unlogged, *if_not_exists, name, options)
        }
        Parsed::Extra(ExtraStatement::CreateRole { kind, name, options }) => bind_create_role(b, *kind, name, options),
        Parsed::Extra(ExtraStatement::Ext(ExtStmt::CreateType { name, body: CreateTypeBody::Listed(rep) })) => {
            bind_create_type(b, name, Some(rep))
        }
        Parsed::Extra(ExtraStatement::CreateDatabase { name, options }) => {
            bind_create_database_options(b, name, options)
        }
        Parsed::Extra(other) => panic!("unexpected statement in test: {other:?}"),
        Parsed::Ast(stmt) => match &**stmt {
            Statement::CreateSchema { .. } => bind_create_schema(b, stmt),
            Statement::CreateDomain(_) => bind_create_domain(b, stmt),
            other => panic!("unexpected statement in test: {other}"),
        },
    })
}

fn err_of(r: Result<BoundStatement>) -> PgError {
    match r {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    }
}

fn options_error(sql: &str, data_type: Oid) -> PgError {
    let opts = sequence_options(sql);
    match with_binder(|b| bind_sequence_options(b, &opts, data_type, None)) {
        Err(e) => e,
        Ok(v) => panic!("expected an error, got {v:?}"),
    }
}

#[test]
fn alter_database_options_follow_alter_database() {
    let option = |name: &str, value| DatabaseOption { name: name.into(), value, pos: None };
    let int = DatabaseOptionValue::Integer;
    let text = |s: &str| DatabaseOptionValue::Text(s.into());
    let bind = |options: &[DatabaseOption]| bind_alter_database_options("d".into(), options);
    // CONNECTION_LIMIT as one word is the same option.
    match bind(&[option("connection_limit", int(123)), option("is_template", DatabaseOptionValue::Default)]).unwrap() {
        AlterAction::DatabaseOptions { conn_limit, is_template, allow_conn, .. } => {
            assert_eq!((conn_limit, is_template, allow_conn), (Some(123), Some(false), None));
        }
        other => panic!("unexpected action {other:?}"),
    }
    assert!(matches!(bind(&[option("tablespace", text("x"))]).unwrap(), AlterAction::DatabaseTablespace { .. }));
    let message = |options: &[DatabaseOption]| bind(options).unwrap_err().into_inner().message;
    assert_eq!(message(&[option("foo", int(1))]), "option \"foo\" not recognized");
    assert_eq!(message(&[option("connection_limit", text("x"))]), "connection_limit requires an integer value");
    assert_eq!(message(&[option("connection_limit", int(-2))]), "invalid connection limit: -2");
    assert_eq!(message(&[option("allow_connections", text("maybe"))]), "allow_connections requires a Boolean value");
    assert_eq!(message(&[option("is_template", int(1)), option("is_template", int(1))]), "conflicting or redundant options");
    assert_eq!(
        message(&[option("tablespace", text("x")), option("is_template", int(1))]),
        "option \"tablespace\" cannot be specified with other options"
    );
}

#[test]
fn integer_text_range_and_syntax() {
    assert_eq!(int_from_text(false, "9223372036854775807", None).unwrap(), i64::MAX);
    assert_eq!(int_from_text(true, "9223372036854775808", None).unwrap(), i64::MIN);
    let e = int_from_text(false, "99999999999999999999", None).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    assert_eq!(e.message, "value \"99999999999999999999\" is out of range for type bigint");
    let e = int_from_text(false, "2.5", None).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(e.message, "invalid input syntax for type bigint: \"2.5\"");
}

#[test]
fn sequence_defaults_fill_every_clause() {
    let opts = sequence_options("create sequence s increment 2 start 10 maxvalue 100");
    let r = with_binder(|b| bind_sequence_options(b, &opts, oids::INT8, None)).unwrap();
    assert_eq!(r.type_oid, Some(oids::INT8));
    assert_eq!(r.increment, Some(2));
    assert_eq!(r.minvalue, Some(SeqBound::Value(1)));
    assert_eq!(r.maxvalue, Some(SeqBound::Value(100)));
    assert_eq!(r.start, Some(10));
    assert_eq!(r.cache, Some(1));
    assert_eq!(r.cycle, Some(false));
}

#[test]
fn descending_sequence_defaults() {
    let opts = sequence_options("create sequence s increment -1");
    let r = with_binder(|b| bind_sequence_options(b, &opts, oids::INT8, None)).unwrap();
    assert_eq!(r.increment, Some(-1));
    assert_eq!(r.maxvalue, Some(SeqBound::Value(-1)));
    assert_eq!(r.minvalue, Some(SeqBound::Value(i64::MIN)));
    assert_eq!(r.start, Some(-1));
}

#[test]
fn sequence_range_errors_match_pg() {
    let e = options_error("create sequence s minvalue 5 maxvalue 3", oids::INT8);
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "MINVALUE (5) must be less than MAXVALUE (3)");

    let e = options_error("create sequence s increment 0", oids::INT8);
    assert_eq!(e.message, "INCREMENT must not be zero");

    let e = options_error("create sequence s maxvalue 100000", oids::INT2);
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "MAXVALUE (100000) is out of range for sequence data type smallint");

    let e = options_error("create sequence s start 1 minvalue 5", oids::INT8);
    assert_eq!(e.message, "START value (1) cannot be less than MINVALUE (5)");

    let e = options_error("create sequence s cache 0", oids::INT8);
    assert_eq!(e.message, "CACHE (0) must be greater than zero");

    let e = options_error("create sequence s increment 2 increment 3", oids::INT8);
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "conflicting or redundant options");

    let e = options_error("create sequence s increment 99999999999999999999", oids::INT8);
    assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
}

#[test]
fn create_sequence_error_positions() {
    // errorConflictingDefElem points at the repeated option; range errors carry no position.
    let e = err_of(bind_sql("create sequence sx increment 2 increment 3"));
    assert_eq!(e.message, "conflicting or redundant options");
    assert_eq!(e.position, Some(32));
    let e = err_of(bind_sql("create sequence sx minvalue 10 start 5"));
    assert_eq!(e.message, "START value (5) cannot be less than MINVALUE (10)");
    assert_eq!(e.position, None);
}

#[test]
fn create_sequence_type_error_points_at_the_type() {
    let e = err_of(bind_sql("CREATE SEQUENCE sequence_testx AS nosuchtype"));
    assert_eq!(e.message, "type \"nosuchtype\" does not exist");
    assert_eq!(e.position, Some(35));
}

#[test]
fn create_sequence_statement() {
    match bind_sql("create sequence s increment 2 start 10 maxvalue 100").unwrap() {
        BoundStatement::CreateSequence(spec) => {
            assert_eq!(spec.name, "s");
            assert_eq!(spec.owned_by, None);
            assert_eq!(spec.options.increment, Some(2));
        }
        _ => panic!("expected CreateSequence"),
    }
}

#[test]
fn schema_reserved_prefix() {
    let e = err_of(bind_sql("create schema pg_x"));
    assert_eq!(e.sqlstate, SqlState::RESERVED_NAME);
    assert_eq!(e.message, "unacceptable schema name \"pg_x\"");
    assert_eq!(e.detail.as_deref(), Some("The prefix \"pg_\" is reserved for system schemas."));
}

#[test]
fn enum_labels() {
    match bind_sql("create type mood as enum ('a','b')").unwrap() {
        BoundStatement::CreateEnum(spec) => {
            assert_eq!(spec.name, "mood");
            assert_eq!(spec.labels, vec!["a".to_string(), "b".to_string()]);
        }
        _ => panic!("expected CreateEnum"),
    }
    let long = "x".repeat(64);
    let e = err_of(bind_sql(&format!("create type mood as enum ('{long}')")));
    assert_eq!(e.sqlstate, SqlState::INVALID_NAME);
    assert_eq!(e.detail.as_deref(), Some("Labels must be 63 bytes or less."));
    let e = err_of(bind_sql("create type mood as enum ('a','a')"));
    assert_eq!(e.sqlstate, SqlState::UNIQUE_VIOLATION);
}

#[test]
fn role_options() {
    match bind_sql("create role r login password 'x' createdb").unwrap() {
        BoundStatement::CreateRole(spec) => {
            assert_eq!(spec.name, "r");
            assert!(spec.can_login);
            assert!(spec.create_db);
            assert_eq!(spec.password.as_deref(), Some("x"));
            assert!(spec.inherit);
        }
        _ => panic!("expected CreateRole"),
    }
    match bind_sql("create role u login password null").unwrap() {
        BoundStatement::CreateRole(spec) => {
            assert_eq!(spec.name, "u");
            assert!(spec.can_login);
            assert_eq!(spec.password, None);
        }
        _ => panic!("expected CreateRole"),
    }
    let e = err_of(bind_sql("create role pg_x"));
    assert_eq!(e.sqlstate, SqlState::RESERVED_NAME);
    assert_eq!(e.message, "role name \"pg_x\" is reserved");
    let e = err_of(bind_sql("create role r connection limit -2"));
    assert_eq!(e.message, "invalid connection limit: -2");
}

#[test]
fn database_defaults() {
    match bind_sql("create database d").unwrap() {
        BoundStatement::CreateDatabase(db) => {
            assert_eq!(db.name, "d");
            assert_eq!(db.connection_limit, -1);
            assert!(db.allow_connections);
            assert!(!db.is_template);
        }
        _ => panic!("expected CreateDatabase"),
    }
}

#[test]
fn domain_check_text() {
    match bind_sql("create domain d as int check (value > 0)").unwrap() {
        BoundStatement::CreateDomain(spec) => {
            assert_eq!(spec.checks.len(), 1);
            assert_eq!(spec.checks[0].expr.sql, "(VALUE > 0)");
        }
        _ => panic!("expected CreateDomain"),
    }
}

#[test]
fn domain_pseudo_base_type_is_42804_at_type_name() {
    let e = err_of(bind_sql("create domain dpseudo as record"));
    assert_eq!(e.sqlstate, SqlState::DATATYPE_MISMATCH);
    assert_eq!(e.message, "\"record\" is not a valid base type for a domain");
    assert_eq!(e.position, Some(26));
}

#[test]
fn composite_type_duplicate_attribute() {
    let e = err_of(bind_sql("create type c as (a int, a text)"));
    assert_eq!(e.sqlstate, SqlState::DUPLICATE_COLUMN);
    assert_eq!(e.message, "column \"a\" specified more than once");
}

#[test]
fn sequence_options_in_any_order_bind_alike() {
    let spec = |sql: &str| match bind_sql(sql).unwrap() {
        BoundStatement::CreateSequence(spec) => spec.options,
        _ => panic!("expected CreateSequence"),
    };
    let a = spec("create sequence s maxvalue 100 as smallint minvalue 3 cache 4 no cycle increment by -1 start with 50");
    let b = spec("create sequence s increment -1 start 50 cache 4 minvalue 3 maxvalue 100 as smallint no cycle");
    assert_eq!(a, b);
    assert_eq!(a.type_oid, Some(oids::INT2));
    assert_eq!(a.increment, Some(-1));
    assert_eq!(a.start, Some(50));
    assert_eq!(a.minvalue, Some(SeqBound::Value(3)));
    assert_eq!(a.maxvalue, Some(SeqBound::Value(100)));
    assert_eq!(a.cache, Some(4));
    // `RESTART` is accepted and ignored for a new sequence; signs may be explicit.
    let c = spec("create sequence s restart increment +3");
    assert_eq!(c.increment, Some(3));
    let d = spec("create sequence s increment - 3");
    assert_eq!(d.increment, Some(-3));
}

#[test]
fn sequence_negative_and_signed_values() {
    let e = options_error("create sequence s increment 0", oids::INT8);
    assert_eq!(e.message, "INCREMENT must not be zero");
    let opts = sequence_options("create sequence s minvalue -10 maxvalue -2 start -5 increment -1");
    let r = with_binder(|b| bind_sequence_options(b, &opts, oids::INT8, None)).unwrap();
    assert_eq!(r.minvalue, Some(SeqBound::Value(-10)));
    assert_eq!(r.maxvalue, Some(SeqBound::Value(-2)));
    assert_eq!(r.start, Some(-5));
    // A signed number kept as text (the ALTER SEQUENCE path) binds the same way.
    let opts = vec![AstSequenceOption::IncrementBy(number_expr("-4"), true)];
    let r = with_binder(|b| bind_sequence_options(b, &opts, oids::INT8, None)).unwrap();
    assert_eq!(r.increment, Some(-4));
}

#[test]
fn sequence_repeated_and_rejected_options() {
    for sql in [
        "create sequence s increment 1 increment by 2",
        "create sequence s as int as bigint",
        "create sequence s cycle no cycle",
        "create sequence s owned by none owned by none",
        "create sequence s as int increment 0 as int",
    ] {
        let e = err_of(bind_sql(sql));
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR, "{sql}");
        assert_eq!(e.message, "conflicting or redundant options", "{sql}");
    }
    let e = err_of(bind_sql("create sequence s as text"));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "sequence type must be smallint, integer, or bigint");
    let e = err_of(bind_sql("create sequence s sequence name x"));
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "invalid sequence option SEQUENCE NAME");
    let e = err_of(bind_sql("create sequence s logged"));
    assert_eq!(e.message, "option \"logged\" not recognized");
    let e = err_of(bind_sql("create sequence s increment 1.5"));
    assert_eq!(e.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(e.message, "invalid input syntax for type bigint: \"1.5\"");
}

#[test]
fn role_options_in_any_order_with_signed_limit() {
    let spec = |sql: &str| match bind_sql(sql).unwrap() {
        BoundStatement::CreateRole(spec) => spec,
        _ => panic!("expected CreateRole"),
    };
    let a = spec("create role r connection limit -1 createdb nologin noinherit password 'x'");
    let b = spec("create role r with password 'x' noinherit nologin createdb connection limit -1");
    assert_eq!(a, b);
    assert_eq!(a.conn_limit, -1);
    assert!(a.create_db && !a.can_login && !a.inherit);
    assert_eq!(spec("create role r connection limit +5").conn_limit, 5);
    // CREATE USER implies LOGIN, an explicit NOLOGIN wins; CREATE GROUP is a plain role.
    assert!(spec("create user u").can_login);
    assert!(!spec("create user u nologin").can_login);
    assert!(!spec("create group g").can_login);
    let c = spec("create role r valid until '2030-01-01 00:00:00+00' superuser");
    assert!(c.superuser);
    assert!(c.valid_until.is_some());
}

#[test]
fn role_option_errors_match_pg() {
    let e = err_of(bind_sql("create role r connection limit -1 connection limit 3"));
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "conflicting or redundant options");
    for sql in ["create role r login nologin", "create role r superuser nosuperuser", "create role r noinherit inherit"] {
        assert_eq!(err_of(bind_sql(sql)).message, "conflicting or redundant options", "{sql}");
    }
    let e = err_of(bind_sql("create role r connection limit - 5"));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "invalid connection limit: -5");
    // A number that does not fit `int` is a syntax error at the number, not a range error.
    let e = crate::parser::parse("create role r connection limit 2147483648").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "syntax error at or near \"2147483648\"");
    let e = crate::parser::parse("create role r foo").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "unrecognized role option \"foo\"");
    let e = crate::parser::parse("create role r unencrypted password 'x'").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "UNENCRYPTED PASSWORD is no longer supported");
}
