//! Differences that review comments found (issue 215): sessions and DDL. Expected values were taken from
//! PostgreSQL 18.7.

use crate::support::{execute, seen, session};
use pgarbor::Database;
use pgarbor_common::{PgError, SqlState};

#[test]
fn an_error_in_a_block_sets_the_parameters_back_at_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET client_encoding = 'latin1'");
    execute(&mut s, "BEGIN");
    execute(&mut s, "SET client_encoding = 'utf8'");
    let error = PgError::new(SqlState::CHARACTER_NOT_IN_REPERTOIRE, "invalid byte sequence");
    s.reject_message(error);
    let changed = s.take_reported_changes();
    assert_eq!(changed, vec![("client_encoding".to_string(), "LATIN1".to_string())]);
    execute(&mut s, "ROLLBACK");
    execute(&mut s, "BEGIN");
    execute(&mut s, "SET work_mem = '6MB'");
    execute(&mut s, "SAVEPOINT a");
    execute(&mut s, "SET work_mem = '7MB'");
    assert!(seen(&mut s, "SELECT 1/0").starts_with("22012"));
    execute(&mut s, "ROLLBACK TO a");
    assert_eq!(seen(&mut s, "SHOW work_mem"), "6MB");
    execute(&mut s, "COMMIT");
    assert_eq!(seen(&mut s, "SHOW work_mem"), "6MB");
}

#[test]
fn an_inference_where_that_is_never_true_fits_no_partial_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE q(a int, b int)");
    execute(&mut s, "CREATE UNIQUE INDEX ON q(a) WHERE a > 0");
    let insert = |w: &str| format!("INSERT INTO q VALUES (1, 1) ON CONFLICT (a) WHERE {w} DO NOTHING");
    for never in ["false AND a > 0", "a > 0 AND false", "NULL"] {
        assert!(seen(&mut s, &insert(never)).starts_with("42P10"), "{never}");
    }
    for proven in ["a > 0 OR false", "a IN (1, 2)"] {
        execute(&mut s, &insert(proven));
    }
    execute(&mut s, "CREATE UNIQUE INDEX ON q(b) WHERE b IS NOT NULL");
    for null in ["NULL", "NULL OR NULL", "NULL AND NULL", "NULL OR false"] {
        execute(&mut s, &format!("INSERT INTO q VALUES (2, 2) ON CONFLICT (b) WHERE {null} DO NOTHING"));
    }
}

#[test]
fn a_foreign_key_to_an_own_partition_finds_the_table_in_use() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int PRIMARY KEY, r int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100)");
    let refused = "55006 cannot ALTER TABLE \"p1\" because it is being used by active queries in this session";
    assert_eq!(seen(&mut s, "ALTER TABLE p ADD FOREIGN KEY (r) REFERENCES p1 (a)"), refused);
}

#[test]
fn a_parents_not_null_keeps_or_refuses_a_childs_not_valid_one() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a(x int)");
    execute(&mut s, "CREATE TABLE a1() INHERITS (a)");
    execute(&mut s, "ALTER TABLE a1 ADD CONSTRAINT n1 NOT NULL x NOT VALID");
    let refused = "55000 incompatible NOT VALID constraint \"n1\" on relation \"a1\"";
    assert_eq!(seen(&mut s, "ALTER TABLE a ADD NOT NULL x"), refused);
    assert_eq!(seen(&mut s, "ALTER TABLE a ADD PRIMARY KEY (x)"), refused);
    execute(&mut s, "CREATE TABLE p(x int) PARTITION BY LIST (x)");
    execute(&mut s, "CREATE TABLE c PARTITION OF p DEFAULT");
    execute(&mut s, "ALTER TABLE c ADD CONSTRAINT cn NOT NULL x NOT VALID");
    assert!(seen(&mut s, "ALTER TABLE p ADD PRIMARY KEY (x)").starts_with("55000"));
    execute(&mut s, "ALTER TABLE a ALTER x SET NOT NULL");
    let valid = "SELECT convalidated, coninhcount FROM pg_constraint WHERE conname = 'n1'";
    assert_eq!(seen(&mut s, valid), "f|Int2(1)");
}
