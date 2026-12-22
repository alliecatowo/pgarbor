use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let s = session(&db, "main");
    (db, s)
}

#[test]
fn is_json_is_a_complete_predicate_for_what_follows_it() {
    let (_db, mut s) = setup();
    let t = |v: &str| Datum::Text(v.into());
    assert_eq!(
        rows(&mut s, "SELECT '{}' IS JSON::text, '1' IS NOT JSON::int, '1' IS JSON AND false, '1' IS JSON = false, '1' IS JSON IS TRUE"),
        vec![vec![t("true"), Datum::Int4(0), Datum::Bool(false), Datum::Bool(false), Datum::Bool(true)]]
    );
}

#[test]
fn common_subexpressions_are_from_items() {
    let (_db, mut s) = setup();
    let t = |v: &str| Datum::Text(v.into());
    assert_eq!(
        rows(&mut s, "SELECT int4, substring, btrim, x FROM cast(1 AS int), substring('abc' FROM 2), trim(' a '), coalesce(2) AS x"),
        vec![vec![Datum::Int4(1), t("bc"), t("a"), Datum::Int4(2)]]
    );
}

#[test]
fn column_options_and_cluster_in_alter_table_lists() {
    let (_db, mut s) = setup();
    for sql in [
        "CREATE TABLE t(a int)",
        "CREATE INDEX i ON t(a)",
        "ALTER TABLE t ALTER COLUMN a SET (n_distinct = 1)",
        "ALTER TABLE t ALTER a RESET (n_distinct)",
        "ALTER TABLE t CLUSTER ON i, ADD COLUMN b int",
        "ALTER TABLE t ADD COLUMN c int, SET WITHOUT CLUSTER",
    ] {
        execute(&mut s, sql);
    }
}

#[test]
fn set_alias_xml_named_statement_and_xml_statistics_expression() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE u(a int)");
    execute(&mut s, "INSERT INTO u VALUES (1)");
    assert_eq!(rows(&mut s, "SELECT set.a FROM u set"), vec![vec![Datum::Int4(1)]]);
    execute(&mut s, "UPDATE u SET a = 2");
    execute(&mut s, "PREPARE xmlforest(int) AS SELECT $1");
    assert_eq!(rows(&mut s, "EXECUTE xmlforest(3)"), vec![vec![Datum::Int4(3)]]);
    execute(&mut s, "CREATE STATISTICS st ON a, (xmlconcat('<a/>')::text) FROM u");
}

#[test]
fn using_expressions_are_not_from_items() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE u(a int)");
    execute(&mut s, "INSERT INTO u VALUES (7)");
    execute(&mut s, "ALTER TABLE u ALTER COLUMN a TYPE text USING CAST(a AS text)");
    execute(&mut s, "ALTER TABLE u ALTER COLUMN a TYPE int USING extract(epoch FROM to_timestamp(a::float8))::int");
    execute(&mut s, "CREATE POLICY p ON u USING (coalesce(a, 0) > 0)");
    assert_eq!(rows(&mut s, "SELECT a FROM u"), vec![vec![Datum::Int4(7)]]);
    execute(&mut s, "DELETE FROM u USING coalesce(7) c WHERE u.a = c");
    assert_eq!(rows(&mut s, "SELECT a FROM u"), Vec::<Vec<Datum>>::new());
}

#[test]
fn common_subexpressions_are_rows_from_members() {
    let (_db, mut s) = setup();
    let t = |v: &str| Datum::Text(v.into());
    assert_eq!(
        rows(&mut s, "SELECT int4, btrim, coalesce FROM ROWS FROM (cast(1 AS int), trim(' a '), coalesce(NULL, 2))"),
        vec![vec![Datum::Int4(1), t("a"), Datum::Int4(2)]]
    );
}

#[test]
fn conflict_targets_take_operator_classes_and_collations() {
    let (_db, mut s) = setup();
    execute(&mut s, "CREATE TABLE t(a text, b int)");
    execute(&mut s, "CREATE UNIQUE INDEX ON t(a text_pattern_ops)");
    execute(&mut s, "INSERT INTO t VALUES ('x', 1)");
    for target in ["a text_pattern_ops", "a varchar_pattern_ops", "a"] {
        execute(&mut s, &format!("INSERT INTO t VALUES ('x', 2) ON CONFLICT ({target}) DO NOTHING"));
    }
    assert_eq!(rows(&mut s, "SELECT b FROM t"), vec![vec![Datum::Int4(1)]]);
    for (target, code) in [("a text_ops", "42P10"), ("a COLLATE \"C\"", "42P10"), ("a nosuch_ops", "42704"), ("a DESC", "42P10")] {
        let sql = format!("INSERT INTO t VALUES ('x', 2) ON CONFLICT ({target}) DO NOTHING");
        let err = s.query(&sql, &[]).expect_err(target);
        assert_eq!(err.sqlstate.code(), code, "{target}");
    }
}

#[test]
fn inherit_is_a_subcommand_like_any_other() {
    let (_db, mut s) = setup();
    for sql in [
        "CREATE TABLE p(a int)",
        "CREATE TABLE c(a int)",
        "ALTER TABLE c * INHERIT p",
        "ALTER TABLE c NO INHERIT p, ADD COLUMN inherit int",
        "ALTER TABLE ONLY c ADD COLUMN b int, INHERIT public.p",
        "ALTER TABLE c * NO INHERIT p",
        "ALTER TABLE c INHERIT p, ADD CHECK (a > 0) NO INHERIT",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_inherits"), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn table_rewrite_triggers_read_the_table_and_reason() {
    let (_db, mut s) = setup();
    for sql in [
        "CREATE TABLE t(a int)",
        "CREATE TABLE log(rel text, reason int)",
        "CREATE FUNCTION f() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log SELECT pg_event_trigger_table_rewrite_oid()::regclass::text, pg_event_trigger_table_rewrite_reason(); END $$",
        "CREATE EVENT TRIGGER e ON table_rewrite EXECUTE FUNCTION f()",
        "ALTER TABLE t ALTER a TYPE bigint",
        "ALTER TABLE t ADD b float8 DEFAULT random()",
    ] {
        execute(&mut s, sql);
    }
    let row = |reason| vec![Datum::Text("t".into()), Datum::Int4(reason)];
    assert_eq!(rows(&mut s, "SELECT rel, reason FROM log"), vec![row(4), row(2)]);
    let err = s.query("SELECT pg_event_trigger_table_rewrite_reason()", &[]).expect_err("outside an event");
    assert_eq!(err.sqlstate.code(), "39P03");
}
