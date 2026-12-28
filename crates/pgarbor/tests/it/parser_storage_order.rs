//! Storage clauses of CREATE TABLE, CREATE TABLE AS and CREATE MATERIALIZED VIEW come in gram.y order (`USING`,
//! then the options, then `TABLESPACE` last). `USING` is reserved, so it names no column, and `ALTER TABLE ONLY
//! (name)` names one relation. Messages and outcomes are from PostgreSQL 18.6.
use crate::support::{execute, session};
use pgarbor::Database;

#[test]
fn storage_clauses_out_of_gram_y_order_are_syntax_errors() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (sql, at) in [
        ("CREATE TABLE tsx1 (x int) TABLESPACE pg_default WITH (fillfactor=70)", "WITH"),
        ("CREATE TABLE m5 (x int) TABLESPACE pg_default USING heap", "USING"),
        ("CREATE TABLE m6 (x int) WITH (fillfactor=70) USING heap", "USING"),
        ("CREATE TABLE m7 (x int) USING heap USING heap", "USING"),
        ("CREATE TABLE m8 (x int) TABLESPACE pg_default TABLESPACE pg_default", "TABLESPACE"),
        ("CREATE TABLE m10 (x int) TABLESPACE pg_default ON COMMIT PRESERVE ROWS", "ON"),
        ("CREATE TABLE ctas_m (x) TABLESPACE pg_default WITH (fillfactor=70) AS SELECT 1", "WITH"),
        ("CREATE MATERIALIZED VIEW mv2 TABLESPACE pg_default USING heap AS SELECT 1", "USING"),
        ("CREATE MATERIALIZED VIEW mv4 TABLESPACE pg_default WITH (fillfactor=70) AS SELECT 1", "WITH"),
    ] {
        let message = s.simple_query(sql).expect_err(sql).message.clone();
        assert_eq!(message, format!("syntax error at or near \"{at}\""), "{sql}");
    }
}

#[test]
fn storage_clauses_in_gram_y_order_are_accepted() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE m1 (x int) WITH (fillfactor=70) TABLESPACE pg_default",
        "CREATE TABLE m4 (x int) USING heap WITH (fillfactor=70) TABLESPACE pg_default",
        "CREATE TEMP TABLE m11 (x int) ON COMMIT DROP",
        "CREATE MATERIALIZED VIEW mv1 USING heap TABLESPACE pg_default AS SELECT 1",
        "CREATE MATERIALIZED VIEW mv3 WITH (fillfactor=70) TABLESPACE pg_default AS SELECT 1",
    ] {
        execute(&mut s, sql);
    }
}

#[test]
fn using_is_reserved_and_names_no_column() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["CREATE TABLE tsx3 (using int)", "CREATE TABLE m12 (x int, using int)", "CREATE TABLE ctas_b5 (using) AS SELECT 1"] {
        let message = s.simple_query(sql).expect_err(sql).message.clone();
        assert_eq!(message, "syntax error at or near \"using\"", "{sql}");
    }
    execute(&mut s, "CREATE TABLE m13 (\"using\" int)");
}

#[test]
fn alter_table_only_with_a_parenthesized_name() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t1 (a int)");
    execute(&mut s, "ALTER TABLE ONLY (t1) ADD COLUMN q1 int");
    execute(&mut s, "ALTER TABLE ONLY (t1) ADD CONSTRAINT ca5 CHECK (a > 0) NOT VALID");
    execute(&mut s, "INSERT INTO t1 (a, q1) VALUES (1, 2)");
    let message = s.simple_query("INSERT INTO t1 (a) VALUES (-1)").expect_err("check").message.clone();
    assert_eq!(message, "new row for relation \"t1\" violates check constraint \"ca5\"");
}
