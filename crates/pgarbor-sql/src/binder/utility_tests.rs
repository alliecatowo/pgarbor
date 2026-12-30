use super::*;
use crate::binder::context::BindSession;
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

fn parse_one(sql: &str) -> Statement {
    Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL parses").remove(0)
}

fn context(env: &CatalogEnv) -> BindContext<'_> {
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
fn explain_body_pos_skips_the_option_header() {
    // `DROP` starts at character 8 (0-based) after `EXPLAIN `, so its 1-based position is 9.
    assert_eq!(explain_body_pos("EXPLAIN DROP TABLE foo", 1), Some(9));
    // Parenthesized options: 8 + 20 characters of `(ANALYZE, COSTS OFF)` + a space.
    assert_eq!(explain_body_pos("EXPLAIN (ANALYZE, COSTS OFF) DROP TABLE foo", 1), Some(30));
    // Legacy words are skipped too, and the start offset is added.
    assert_eq!(explain_body_pos("explain analyze verbose drop table foo", 3), Some(27));
}

fn explain_options_of(sql: &str) -> Vec<UtilityOption> {
    match parse_one(sql) {
        Statement::Explain { options: Some(list), .. } => list,
        other => panic!("unexpected parse: {other:?}"),
    }
}

#[test]
fn execute_arg_count_mismatch_is_42601() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let src = SourceMap::new("execute p(1, 2)");
    let args = vec![BoundExpr::bool_const(true), BoundExpr::bool_const(false)];
    let err = coerce_execute_args(&context(&env), &src, "p", args, &[TypeId::INT4]).err().expect("count error");
    assert_eq!(err.sqlstate.0, *b"42601");
    assert_eq!(err.message, "wrong number of parameters for prepared statement \"p\"");
    assert_eq!(err.detail.as_deref(), Some("Expected 1 parameters but got 2."));
    Ok(())
}

#[test]
fn explain_analyze_json_options() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = context(&env);
    let sql = "explain (analyze, format json) select 1";
    let src = SourceMap::new(sql);
    let b = Binder::new(&ctx, &src);
    let o = parse_explain_options(&b, &explain_options_of(sql))?;
    assert!(o.analyze);
    assert_eq!(o.format, ExplainFormat::Json);
    assert!(o.timing, "TIMING follows ANALYZE");
    Ok(())
}

#[test]
fn maintenance_boolean_error_has_no_position() {
    let opt = MaintenanceOption { name: "VERBOSE".to_string(), value: Some("maybe".to_string()), pos: Some(10) };
    let err = def_get_boolean(&opt).err().expect("boolean error");
    assert_eq!(err.sqlstate.0, *b"42601");
    assert_eq!(err.message, "verbose requires a Boolean value");
    assert_eq!(err.position, None);
}

#[test]
fn explain_option_errors() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = context(&env);

    let sql = "explain (foo) select 1";
    let src = SourceMap::new(sql);
    let b = Binder::new(&ctx, &src);
    let err = parse_explain_options(&b, &explain_options_of(sql)).err().expect("unknown option");
    assert_eq!(err.sqlstate.0, *b"42601");
    assert_eq!(err.message, "unrecognized EXPLAIN option \"foo\"");
    assert_eq!(err.position, Some(10));

    let sql = "explain (format bad) select 1";
    let src = SourceMap::new(sql);
    let b = Binder::new(&ctx, &src);
    let err = parse_explain_options(&b, &explain_options_of(sql)).err().expect("bad format");
    assert_eq!(err.sqlstate.0, *b"22023");
    assert_eq!(err.message, "unrecognized value for EXPLAIN option \"format\": \"bad\"");

    let sql = "explain (wal) select 1";
    let src = SourceMap::new(sql);
    let b = Binder::new(&ctx, &src);
    let err = parse_explain_options(&b, &explain_options_of(sql)).err().expect("wal without analyze");
    assert_eq!(err.message, "EXPLAIN option WAL requires ANALYZE");
    Ok(())
}

#[test]
fn deallocate_all_and_named() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = context(&env);
    let src = SourceMap::new("deallocate all");
    let mut b = Binder::new(&ctx, &src);
    let all = bind_deallocate(&mut b, &parse_one("deallocate all"))?;
    assert_eq!(all, BoundStatement::Deallocate(None));
    let named = bind_deallocate(&mut b, &parse_one("deallocate p"))?;
    assert_eq!(named, BoundStatement::Deallocate(Some("p".to_string())));
    Ok(())
}

#[test]
fn notify_and_unlisten_all() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = context(&env);
    let src = SourceMap::new("notify ch, 'payload'");
    let mut b = Binder::new(&ctx, &src);
    let out = bind_notify(&mut b, &parse_one("notify ch, 'payload'"))?;
    assert_eq!(out, BoundStatement::Notify { channel: "ch".to_string(), payload: Some("payload".to_string()) });
    let out = bind_notify(&mut b, &parse_one("unlisten *"))?;
    assert_eq!(out, BoundStatement::Unlisten(None));
    Ok(())
}

#[test]
fn lock_missing_table_is_42p01() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = context(&env);
    let src = SourceMap::new("lock table nosuch in share mode nowait");
    let mut b = Binder::new(&ctx, &src);
    let err = bind_lock(&mut b, &parse_one("lock table nosuch in share mode nowait")).err().expect("missing table");
    assert_eq!(err.sqlstate.0, *b"42P01");
    Ok(())
}

#[test]
fn maintenance_option_values_follow_def_get_boolean_and_parse_int() {
    let opt = |v: Option<&str>| MaintenanceOption { name: "TRUNCATE".to_string(), value: v.map(str::to_string), pos: None };
    assert_eq!(def_get_boolean(&opt(None)).ok(), Some(true));
    assert_eq!(def_get_boolean(&opt(Some("OFF"))).ok(), Some(false));
    assert_eq!(def_get_boolean(&opt(Some("1"))).ok(), Some(true));
    assert!(def_get_boolean(&opt(Some("yes"))).is_err());
    assert!(def_get_boolean(&opt(Some("2"))).is_err());
    assert_eq!(buffer_usage_limit_kb("16 GB"), Some(16_777_216));
    assert_eq!(buffer_usage_limit_kb("127 kB"), Some(127));
    assert_eq!(buffer_usage_limit_kb("1 TB"), Some(1_073_741_824));
    assert_eq!(buffer_usage_limit_kb("abc"), None);

    let bul = |v: &str| MaintenanceOption { name: "BUFFER_USAGE_LIMIT".to_string(), value: Some(v.to_string()), pos: None };
    let hint = |v: &str| check_buffer_usage_limit(&bul(v)).err().and_then(|e| e.into_inner().hint);
    assert!(check_buffer_usage_limit(&bul("128 kB")).is_ok());
    assert_eq!(hint("2 TB").as_deref(), Some("Value exceeds integer range."));
    assert_eq!(hint("1 XB").as_deref(), Some(MEMORY_UNITS_HINT));
    assert_eq!(hint("16777217 kB"), None);
    assert_eq!(hint("abc"), None);
}

#[test]
fn prepare_declared_param_type() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = context(&env);
    let sql = "prepare p (int) as select $1";
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    match bind_prepare(&mut b, &parse_one(sql), sql)? {
        BoundStatement::Prepare(p) => assert_eq!(p.param_types, vec![TypeId::INT4]),
        other => panic!("unexpected: {other:?}"),
    }
    Ok(())
}

#[test]
fn execute_coerces_text_literal_to_int() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let src = SourceMap::new("execute p('1')");
    let args = vec![BoundExpr::constant(pgarbor_types::Datum::Text("1".to_string()), TypeId::INT4)];
    let out = coerce_execute_args(&context(&env), &src, "p", args, &[TypeId::INT4])?;
    assert_eq!(out.len(), 1);
    Ok(())
}
