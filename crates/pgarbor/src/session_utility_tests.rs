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

fn listening_channels(s: &mut Session) -> Result<Vec<String>> {
    let out = s.simple_query("SELECT * FROM pg_listening_channels() ORDER BY 1")?;
    match out.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => Ok(rows
            .iter()
            .filter_map(|r| match r.first() {
                Some(Datum::Text(v)) => Some(v.clone()),
                _ => None,
            })
            .collect()),
        _ => panic!("expected rows from pg_listening_channels()"),
    }
}

#[test]
fn do_block_listen_subtransaction_rollback_and_unlisten() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "LISTEN outer_ch; \
         DO $$ \
         BEGIN \
             BEGIN \
                 LISTEN inner_ch; \
                 RAISE EXCEPTION 'boom'; \
             EXCEPTION WHEN others THEN \
                 NULL; \
             END; \
         END $$;",
    )?;
    assert_eq!(listening_channels(&mut s)?, vec!["outer_ch".to_string()]);

    s.simple_query("DO $$ BEGIN UNLISTEN outer_ch; END $$;")?;
    assert!(listening_channels(&mut s)?.is_empty());
    Ok(())
}

#[test]
fn do_block_discard_sequences_clears_currval() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE SEQUENCE s_disc; SELECT nextval('s_disc');")?;
    s.simple_query("DO $$ BEGIN DISCARD SEQUENCES; END $$;")?;
    let err = s.simple_query("SELECT currval('s_disc')").expect_err("currval must fail after DISCARD SEQUENCES");
    assert_eq!(err.sqlstate.code(), "55000");
    Ok(())
}

#[test]
fn do_block_discard_temp_drops_temp_tables_and_rolls_back() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE TEMP TABLE t_disc (id int); INSERT INTO t_disc VALUES (1);")?;

    s.simple_query("BEGIN; DO $$ BEGIN DISCARD TEMP; END $$;")?;
    let missing = s.simple_query("SELECT count(*) FROM t_disc").expect_err("temp table dropped inside txn");
    assert_eq!(missing.sqlstate.code(), "42P01");
    s.simple_query("ROLLBACK;")?;

    let restored = s.simple_query("SELECT count(*) FROM t_disc")?;
    match restored.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => {
            assert_eq!(rows.first().and_then(|r| r.first()), Some(&Datum::Int8(1)));
        }
        _ => panic!("expected count(*) row after rollback"),
    }

    s.simple_query("DO $$ BEGIN DISCARD TEMP; END $$;")?;
    let gone = s.simple_query("SELECT count(*) FROM t_disc").expect_err("temp table dropped after commit");
    assert_eq!(gone.sqlstate.code(), "42P01");
    Ok(())
}

#[test]
fn do_block_discard_plans_drains_flag_and_clears_cached_plans() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "CREATE TABLE t_plan (a int); \
         INSERT INTO t_plan VALUES (7); \
         SET plan_cache_mode = 'force_generic_plan'; \
         PREPARE p_disc (int) AS SELECT $1 + 1; \
         EXECUTE p_disc(1); \
         CREATE FUNCTION f_disc() RETURNS int LANGUAGE plpgsql AS $$ DECLARE v int; BEGIN SELECT a INTO v FROM t_plan WHERE a IS NOT NULL LIMIT 1; RETURN v; END $$; \
         SELECT f_disc();",
    )?;
    assert!(!s.prepared.plpgsql.borrow().is_empty(), "expected cached plpgsql plan before DISCARD PLANS");

    s.simple_query("DO $$ BEGIN DISCARD PLANS; END $$;")?;
    assert!(!s.prepared.plans_discarded.get(), "plans_discarded flag must be drained after with_exec");
    assert!(s.prepared.plpgsql.borrow().is_empty());
    assert!(s.prepared.plsql_plans.borrow().is_empty());
    assert!(s.prepared.get("p_disc").and_then(|p| p.generic_plan.as_ref()).is_none());

    let out = s.simple_query("EXECUTE p_disc(41)")?;
    match out.first().map(|o| &o.result) {
        Some(StatementResult::Rows { rows, .. }) => {
            assert_eq!(rows.first().and_then(|r| r.first()), Some(&Datum::Int4(42)));
        }
        _ => panic!("expected EXECUTE p_disc(41) to return 42"),
    }
    Ok(())
}

#[test]
fn do_block_discard_all_is_rejected() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    let err = s.simple_query("DO $$ BEGIN DISCARD ALL; END $$;").expect_err("DISCARD ALL must fail inside DO");
    assert_eq!(err.sqlstate.code(), "25001");
    Ok(())
}
