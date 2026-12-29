use super::*;
use crate::database::Database;
use crate::types::SessionOptions;

#[test]
fn bool_literals_follow_pg_parse_bool() {
    assert_eq!(parse_bool_literal("on"), Some(true));
    assert_eq!(parse_bool_literal(" OFF "), Some(false));
    assert_eq!(parse_bool_literal("t"), Some(true));
    assert_eq!(parse_bool_literal("fals"), Some(false));
    assert_eq!(parse_bool_literal("yes"), Some(true));
    assert_eq!(parse_bool_literal("n"), Some(false));
    assert_eq!(parse_bool_literal("1"), Some(true));
    assert_eq!(parse_bool_literal("0"), Some(false));
    assert_eq!(parse_bool_literal("o"), None);
    assert_eq!(parse_bool_literal(""), None);
    assert_eq!(parse_bool_literal("maybe"), None);
}

#[test]
fn unrecognized_parameter_message() {
    let e = unrecognized("foo");
    assert!(e.sqlstate == SqlState::UNDEFINED_OBJECT);
    assert_eq!(e.message, "unrecognized configuration parameter \"foo\"");
}

#[test]
fn single_value_rules() {
    assert_eq!(single_value("x", &["a".to_string()]).ok(), Some("a".to_string()));
    assert!(single_value("x", &[]).is_err());
    assert!(single_value("x", &["a".to_string(), "b".to_string()]).is_err());
}

#[test]
fn role_none_means_no_role() {
    assert_eq!(role_arg(&["none".to_string()]).ok(), Some(None));
    assert_eq!(role_arg(&["app".to_string()]).ok(), Some(Some("app".to_string())));
}

#[test]
fn text_column_shape() {
    let c = text_column("DateStyle");
    assert_eq!(c.name, "DateStyle");
    assert_eq!(c.type_oid, TypeId::TEXT.oid);
    assert_eq!(c.type_len, -1);
}

#[test]
fn show_datestyle_returns_canonical_column() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    let out = s.simple_query("SHOW datestyle")?;
    match out.first().map(|o| &o.result) {
        Some(StatementResult::Rows { columns, rows, .. }) => {
            assert_eq!(columns[0].name, "DateStyle");
            assert!(matches!(rows.first().and_then(|r| r.first()), Some(Datum::Text(v)) if v == "ISO, MDY"));
        }
        _ => panic!("SHOW datestyle must return rows"),
    }
    Ok(())
}

#[test]
fn discard_all_inside_block_is_rejected() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    match s.simple_query("BEGIN; DISCARD ALL") {
        Err(e) => assert!(e.sqlstate == SqlState::ACTIVE_SQL_TRANSACTION),
        Ok(_) => panic!("DISCARD ALL must fail inside a transaction block"),
    }
    Ok(())
}

#[test]
fn set_unknown_role_is_22023() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    match s.simple_query("SET ROLE nobody") {
        Err(e) => {
            assert!(e.sqlstate == SqlState::INVALID_PARAMETER_VALUE);
            assert_eq!(e.message, "role \"nobody\" does not exist");
        }
        Ok(_) => panic!("SET ROLE nobody must fail"),
    }
    Ok(())
}

#[test]
fn listen_notify_delivers_one_notification_at_commit() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("LISTEN ch; NOTIFY ch, 'x'")?;
    let got = s.take_notifications();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, "x");
    Ok(())
}

#[test]
fn set_time_zone_utc_then_show() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("SET TIME ZONE 'UTC'")?;
    let out = s.simple_query("SHOW TimeZone")?;
    match out.first().map(|o| &o.result) {
        Some(StatementResult::Rows { columns, rows, .. }) => {
            assert_eq!(columns[0].name, "TimeZone");
            assert!(matches!(rows.first().and_then(|r| r.first()), Some(Datum::Text(v)) if v == "UTC"));
        }
        _ => panic!("SHOW TimeZone must return rows"),
    }
    Ok(())
}

#[test]
fn show_all_has_three_columns() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    let out = s.simple_query("SHOW ALL")?;
    match out.first().map(|o| &o.result) {
        Some(StatementResult::Rows { columns, .. }) => {
            let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, vec!["name", "setting", "description"]);
        }
        _ => panic!("SHOW ALL must return rows"),
    }
    Ok(())
}

#[test]
fn sequence_column_select_acl_end_to_end() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE ROLE r_seq LOGIN; CREATE SEQUENCE s_cat21; GRANT SELECT (last_value) ON s_cat21 TO r_seq;")?;
    let err = s
        .simple_query("GRANT SELECT (last_value) ON SEQUENCE s_cat21 TO r_seq;")
        .expect_err("GRANT (col) ON SEQUENCE must fail 0LP01 matching PG 18.7");
    assert_eq!(err.sqlstate.code(), "0LP01");

    let attacl = s.simple_query("SELECT attacl::text FROM pg_attribute WHERE attrelid = 's_cat21'::regclass AND attname = 'last_value'")?;
    match attacl.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => {
            assert!(matches!(rows.first().and_then(|r| r.first()), Some(Datum::Text(v)) if v.contains("r_seq=r/")));
        }
        _ => panic!("expected attacl row"),
    }

    let privs = s.simple_query("SELECT has_column_privilege('r_seq', 's_cat21', 'last_value', 'SELECT'), has_column_privilege('r_seq', 's_cat21', 'log_cnt', 'SELECT')")?;
    match privs.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => {
            assert_eq!(rows.first().map(Vec::as_slice), Some(&[Datum::Bool(true), Datum::Bool(false)][..]));
        }
        _ => panic!("expected has_column_privilege row"),
    }

    s.simple_query("SET ROLE r_seq")?;
    let lv = s.simple_query("SELECT last_value FROM s_cat21")?;
    match lv.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => {
            assert_eq!(rows.first().and_then(|r| r.first()), Some(&Datum::Int8(1)));
        }
        _ => panic!("expected last_value row"),
    }
    let cnt = s.simple_query("SELECT count(*) FROM s_cat21")?;
    match cnt.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => {
            assert_eq!(rows.first().and_then(|r| r.first()), Some(&Datum::Int8(1)));
        }
        _ => panic!("expected count(*) row"),
    }
    let denied = s.simple_query("SELECT log_cnt FROM s_cat21").expect_err("ungranted column must fail 42501");
    assert_eq!(denied.sqlstate.code(), "42501");

    s.simple_query("RESET ROLE")?;
    let dep = s.simple_query("DROP ROLE r_seq").expect_err("role referenced by attacl must fail 2BP01");
    assert_eq!(dep.sqlstate.code(), "2BP01");
    s.simple_query("DROP OWNED BY r_seq; DROP ROLE r_seq;")?;
    Ok(())
}
