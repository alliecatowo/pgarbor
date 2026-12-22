//! Restricted catalogs, TABLESAMPLE subplans in EXPLAIN, and RETURNING row aliases in rules.

mod support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn restricted_catalogs_need_the_privilege() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(4242, 'secret')");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "SET ROLE reader");
    for name in ["pg_largeobject", "pg_authid"] {
        let sql = format!("SELECT count(*) FROM {name}");
        let error = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((error.sqlstate.code(), error.message), ("42501", format!("permission denied for table {name}")));
    }
}

#[test]
fn explain_shows_the_subplan_of_a_sampling_argument() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t TABLESAMPLE bernoulli((SELECT 50))");
    assert!(plan.iter().flatten().any(|d| matches!(d, Datum::Text(t) if t.contains("InitPlan 1"))), "{plan:?}");
}

#[test]
fn a_rule_keeps_its_returning_row_alias() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int, a int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1)");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM t");
    execute(
        &mut s,
        "CREATE RULE r AS ON UPDATE TO v DO INSTEAD UPDATE t SET a = NEW.a WHERE id = OLD.id \
         RETURNING WITH (NEW AS after_row) after_row.id, after_row.a",
    );
    let got = rows(&mut s, "UPDATE v SET a = 5 WHERE id = 1 RETURNING *");
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(5)]]);
}

#[test]
fn every_role_reads_pg_subscription_but_its_connection_string() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "SET ROLE reader");
    execute(&mut s, "SELECT count(*) FROM pg_subscription");
    execute(&mut s, "SELECT subname, subenabled FROM pg_subscription WHERE subowner = 10");
    for sql in ["SELECT subconninfo FROM pg_subscription", "SELECT * FROM pg_subscription"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(
            (error.sqlstate.code(), error.message),
            ("42501", "permission denied for table pg_subscription".to_string())
        );
    }
    let got = rows(
        &mut s,
        "SELECT has_table_privilege('pg_class', 'SELECT'), has_table_privilege('pg_authid', 'SELECT'), \
         has_table_privilege('pg_subscription', 'SELECT'), \
         has_any_column_privilege('pg_subscription', 'SELECT'), \
         has_column_privilege('pg_subscription', 'subname', 'SELECT'), \
         has_column_privilege('pg_subscription', 'subconninfo', 'SELECT')",
    );
    let want = [true, false, false, true, true, false].map(Datum::Bool).to_vec();
    assert_eq!(got, vec![want]);
}

#[test]
fn sql_drop_fires_only_for_the_command_that_dropped() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE victim(a int)");
    execute(&mut s, "CREATE TABLE ev(tag text, schema_name text)");
    execute(
        &mut s,
        "CREATE FUNCTION etf() RETURNS event_trigger LANGUAGE plpgsql AS $$BEGIN \
         INSERT INTO ev SELECT tg_tag, schema_name FROM pg_event_trigger_dropped_objects() \
         WHERE original; END$$",
    );
    execute(&mut s, "CREATE EVENT TRIGGER et ON sql_drop EXECUTE FUNCTION etf()");
    execute(
        &mut s,
        "CREATE FUNCTION dropper() RETURNS int LANGUAGE plpgsql AS $$BEGIN DROP TABLE victim; \
         RETURN 1; END$$",
    );
    execute(&mut s, "CREATE TABLE z AS SELECT dropper()");
    execute(&mut s, "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'");
    execute(&mut s, "CREATE TRIGGER tr BEFORE INSERT ON z FOR EACH ROW EXECUTE FUNCTION tf()");
    execute(&mut s, "DROP TRIGGER tr ON z");
    let text = |v: &str| Datum::Text(v.into());
    assert_eq!(
        rows(&mut s, "SELECT tag, schema_name FROM ev ORDER BY tag"),
        vec![vec![text("DROP TABLE"), text("public")], vec![text("DROP TRIGGER"), text("public")]]
    );
}

#[test]
fn column_grants_cover_counting_but_not_whole_rows() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, b int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 2)");
    execute(&mut s, "CREATE ROLE col_reader");
    execute(&mut s, "GRANT SELECT (a) ON t TO col_reader");
    execute(&mut s, "SET ROLE col_reader");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), vec![vec![Datum::Int8(1)]]);
    for sql in ["SELECT t FROM t", "SELECT count(t.*) FROM t", "SELECT b FROM t"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "42501", "{sql}");
    }
}

#[test]
fn a_column_grant_lets_the_role_read_that_column_only() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE cg(a int, b int)");
    execute(&mut s, "INSERT INTO cg VALUES (1, 2)");
    execute(&mut s, "CREATE ROLE cgr");
    execute(&mut s, "GRANT SELECT (a) ON cg TO cgr");
    execute(&mut s, "SET ROLE cgr");
    assert_eq!(rows(&mut s, "SELECT a FROM cg"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM cg"), vec![vec![Datum::Int8(1)]]);
    for sql in [
        "SELECT b FROM cg",
        "SELECT * FROM cg",
        "SELECT a FROM cg WHERE b = 2",
        "SELECT cg FROM cg",
        "SELECT x.a FROM cg x JOIN cg y ON x.b = y.b",
        "COPY cg TO STDOUT",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.message), ("42501", "permission denied for table cg".to_string()), "{sql}");
    }
}

#[test]
fn role_settings_forms_are_stored_per_database() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r");
    execute(&mut s, "SET work_mem = '2MB'");
    execute(&mut s, "ALTER ROLE r SET work_mem FROM CURRENT");
    execute(&mut s, "ALTER ROLE r IN DATABASE postgres SET work_mem = '3MB'");
    let count = "SELECT count(*) FROM pg_db_role_setting WHERE setrole = 'r'::regrole";
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(2)]]);
    execute(&mut s, "ALTER ROLE r IN DATABASE postgres RESET ALL");
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(1)]]);
    execute(&mut s, "ALTER ROLE r RESET ALL");
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn a_failed_concurrent_build_leaves_an_invalid_index() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "INSERT INTO t VALUES (1), (1)");
    s.simple_query("CREATE UNIQUE INDEX CONCURRENTLY i ON t(a)").expect_err("duplicates");
    let valid = "SELECT indisvalid FROM pg_index WHERE indrelid = 't'::regclass";
    assert_eq!(rows(&mut s, valid), vec![vec![Datum::Bool(false)]]);
    execute(&mut s, "INSERT INTO t VALUES (1)");
    execute(&mut s, "DELETE FROM t");
    execute(&mut s, "REINDEX INDEX i");
    assert_eq!(rows(&mut s, valid), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn a_record_function_must_return_its_column_definition_list() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f() RETURNS record LANGUAGE plpgsql AS 'begin return row(1,2); end'");
    for (columns, ty) in [("a int, b bigint", "bigint"), ("a int, b text", "text")] {
        let sql = format!("SELECT * FROM f() AS x({columns})");
        let error = s.simple_query(&sql).expect_err(&sql);
        assert_eq!(error.message, "returned record type does not match expected record type");
        let detail = format!("Returned type integer does not match expected type {ty} in column \"b\" (position 2).");
        assert_eq!(error.detail.as_deref(), Some(detail.as_str()));
    }
    let got = rows(&mut s, "SELECT * FROM f() AS x(a int, b int)");
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(2)]]);
}

#[test]
fn skip_locked_with_order_and_limit_locks_only_the_rows_returned() {
    let db = Database::in_memory().expect("database");
    let mut a = session(&db, "main");
    let mut b = session(&db, "main");
    execute(&mut a, "CREATE TABLE q(id int)");
    execute(&mut a, "INSERT INTO q VALUES (3), (1), (2)");
    let take = "SELECT id FROM q ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED";
    for (s, id) in [(&mut a, 1), (&mut b, 2)] {
        execute(s, "BEGIN");
        assert_eq!(rows(s, take), vec![vec![Datum::Int4(id)]]);
    }
}
