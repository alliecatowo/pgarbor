//! After a concurrent update, `IN` and `EXISTS` conditions of UPDATE and DELETE are joins that are checked again with the
//! partner the row had. Expectations taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;
use std::time::Duration;

#[test]
fn a_new_version_is_tested_against_the_partner_the_row_had() {
    let cases: [(&str, &[(i32, i32, i32)]); 4] = [
        // Row 1 had no partner with its new key: the recheck does not look for another one.
        ("UPDATE t SET v = v + 1 WHERE EXISTS (SELECT 1 FROM s WHERE s.k = t.k)", &[(1, 5, 0), (2, 2, 1), (3, 3, 0)]),
        ("DELETE FROM t WHERE k IN (SELECT k FROM s)", &[(1, 5, 0), (3, 3, 0)]),
        // An antijoin's row has no partner: the new version passes.
        ("UPDATE t SET v = v + 1 WHERE NOT EXISTS (SELECT 1 FROM s WHERE s.k = t.k)", &[(1, 5, 0), (2, 2, 0), (3, 3, 1)]),
        ("UPDATE t SET v = v + 1 WHERE k IN (SELECT s.k FROM s, u WHERE u.k = s.k)", &[(1, 5, 0), (2, 2, 1), (3, 3, 0)]),
    ];
    for (statement, expected) in cases {
        let db = Database::in_memory().expect("create");
        let mut a = session(&db, "main");
        execute(&mut a, "CREATE TABLE t (id int PRIMARY KEY, k int, v int)");
        execute(&mut a, "CREATE TABLE s (k int)");
        execute(&mut a, "CREATE TABLE u (k int)");
        execute(&mut a, "INSERT INTO t VALUES (1, 1, 0), (2, 2, 0), (3, 3, 0)");
        execute(&mut a, "INSERT INTO s VALUES (1), (2), (5)");
        execute(&mut a, "INSERT INTO u VALUES (1), (2)");
        execute(&mut a, "BEGIN");
        execute(&mut a, "UPDATE t SET k = 5 WHERE id = 1");
        std::thread::scope(|scope| {
            // A session stays on the thread it was made on.
            let waiting = scope.spawn(|| execute(&mut session(&db, "main"), statement));
            std::thread::sleep(Duration::from_millis(200));
            execute(&mut a, "COMMIT");
            waiting.join().expect("the waiting statement");
        });
        let expected: Vec<Vec<Datum>> = expected.iter().map(|r| vec![Datum::Int4(r.0), Datum::Int4(r.1), Datum::Int4(r.2)]).collect();
        assert_eq!(rows(&mut a, "SELECT id, k, v FROM t ORDER BY id"), expected, "{statement}");
    }
}

#[test]
fn a_nested_semijoin_is_joined_by_columns_its_rows_have() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, k int)");
    execute(&mut s, "CREATE TABLE s (k int)");
    execute(&mut s, "CREATE TABLE u (k int)");
    execute(&mut s, "CREATE INDEX ON t (k)");
    execute(&mut s, "CREATE INDEX ON s (k)");
    execute(&mut s, "INSERT INTO t SELECT g, g FROM generate_series(1, 3000) g");
    execute(&mut s, "INSERT INTO s SELECT g % 7 FROM generate_series(1, 40) g");
    execute(&mut s, "INSERT INTO u VALUES (1), (2)");
    execute(&mut s, "ANALYZE");
    let query = "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM s WHERE s.k = t.k AND EXISTS (SELECT 1 FROM u WHERE u.k = s.k)) ORDER BY id";
    assert_eq!(rows(&mut s, query), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
}

/// `setup`, then `statement` in a second session while a first one holds `change` uncommitted. The statement's rows
/// and the table afterwards.
fn run_beside(setup: &[&str], change: &str, statement: &str) -> (Vec<Vec<Datum>>, Vec<Vec<Datum>>) {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    for sql in setup {
        execute(&mut a, sql);
    }
    execute(&mut a, "BEGIN");
    execute(&mut a, change);
    let out = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| rows(&mut session(&db, "main"), statement));
        std::thread::sleep(Duration::from_millis(200));
        execute(&mut a, "COMMIT");
        waiting.join().expect("the waiting statement")
    });
    (out, rows(&mut a, "SELECT id, k, v FROM t ORDER BY id"))
}

fn triples(values: &[(i32, i32, i32)]) -> Vec<Vec<Datum>> {
    values.iter().map(|r| vec![Datum::Int4(r.0), Datum::Int4(r.1), Datum::Int4(r.2)]).collect()
}

#[test]
fn the_partner_is_found_as_it_was_before_the_statement_wrote_it() {
    let setup = ["CREATE TABLE t (id int PRIMARY KEY, k int, v int)", "INSERT INTO t VALUES (1, 1, 10), (2, 1, 10), (3, 1, 10)"];
    let updated: &[(i32, i32, i32)] = &[(1, 1, 11), (2, 1, 11), (3, 1, 51)];
    let cases: [(&str, &[(i32, i32, i32)]); 4] = [
        ("UPDATE t SET v = v + 1 WHERE k IN (SELECT id FROM t WHERE v = 10)", updated),
        ("UPDATE t SET v = v + 1 WHERE EXISTS (SELECT 1 FROM t o WHERE o.id = t.k AND o.v = 10)", updated),
        ("DELETE FROM t WHERE EXISTS (SELECT 1 FROM t o WHERE o.id = t.k)", &[]),
        ("UPDATE t SET v = v + 1, id = id + 100 WHERE k IN (SELECT id FROM t)", &[(101, 1, 11), (102, 1, 11), (103, 1, 51)]),
    ];
    for (statement, expected) in cases {
        let (_, table) = run_beside(&setup, "UPDATE t SET v = 50 WHERE id = 3", &format!("{statement} RETURNING *"));
        assert_eq!(table, triples(expected), "{statement}");
    }
}

/// A hash join reads the newest partner of its table first.
#[test]
fn of_several_partners_the_recheck_takes_the_one_the_join_met() {
    let update = "UPDATE t SET v = v + 1 WHERE EXISTS (SELECT 1 FROM s WHERE s.k = t.k AND s.x < t.v) RETURNING *";
    let lock = "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM s WHERE s.k = t.k AND s.x < t.v) FOR UPDATE";
    let cases: [(&str, &str, &[(i32, i32, i32)], i32); 4] = [
        ("(1, 1), (1, 5)", update, &[], 3),
        ("(1, 1), (1, 5)", lock, &[], 3),
        ("(1, 5), (1, 1)", update, &[(1, 1, 4)], 4),
        ("(1, 5), (1, 1)", lock, &[(1, 1, 3)], 3),
    ];
    for (partners, statement, returned, v) in cases {
        let insert = format!("INSERT INTO s VALUES {partners}");
        let setup = ["CREATE TABLE t (id int PRIMARY KEY, k int, v int)", "CREATE TABLE s (k int, x int)", "INSERT INTO t VALUES (1, 1, 10)", &insert];
        let (out, table) = run_beside(&setup, "UPDATE t SET v = 3 WHERE id = 1", statement);
        assert_eq!(out, triples(returned), "{partners} {statement}");
        assert_eq!(table, triples(&[(1, 1, v)]), "{partners} {statement}");
    }
}

#[test]
fn a_recheck_refuses_a_function_row_whose_type_changed() {
    let db = Database::in_memory().expect("create");
    let mut a = session(&db, "main");
    for sql in [
        "CREATE TYPE rta_type AS (b bytea)",
        "CREATE FUNCTION rta_func() RETURNS rta_type LANGUAGE plpgsql AS $$ BEGIN RETURN ROW('x'::bytea); END $$",
        "CREATE FUNCTION rta_exec(cmd text) RETURNS int LANGUAGE plpgsql AS $$ BEGIN EXECUTE cmd; RETURN 1; END $$",
        "CREATE TABLE t (s text, n int)",
        "INSERT INTO t VALUES (NULL, NULL)",
        "BEGIN",
        "UPDATE t SET n = 0",
    ] {
        execute(&mut a, sql);
    }
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            let update = "UPDATE t SET s = x::text, n = (SELECT rta_exec('ALTER TYPE rta_type ALTER ATTRIBUTE b TYPE text')) \
                          FROM rta_func() x";
            session(&db, "main").query(update, &[]).map(|_| ()).map_err(|e| e.message.to_string())
        });
        std::thread::sleep(Duration::from_millis(200));
        execute(&mut a, "COMMIT");
        assert_eq!(
            waiting.join().expect("the waiting statement"),
            Err("row type of datum tuple was altered after the datum's creation".to_string())
        );
    });
}

#[test]
fn a_table_may_name_its_own_row_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE rowself_def (a int, b int DEFAULT ('(5,6)'::rowself_def).a)");
    execute(&mut s, "INSERT INTO rowself_def (a) VALUES (1)");
    assert_eq!(rows(&mut s, "SELECT a, b FROM rowself_def"), vec![vec![Datum::Int4(1), Datum::Int4(5)]]);
    execute(
        &mut s,
        "CREATE TABLE rowself_tbl (a int, b int, k int) PARTITION BY LIST ((CASE WHEN k > 0 THEN '(1,2,0)'::rowself_tbl ELSE '(3,4,0)'::rowself_tbl END))",
    );
    execute(&mut s, "CREATE TABLE rowself_tbl_1 PARTITION OF rowself_tbl FOR VALUES IN ('(1,2,0)')");
    execute(&mut s, "CREATE TABLE rowself_tbl_2 PARTITION OF rowself_tbl FOR VALUES IN ('(3,4,0)')");
    execute(&mut s, "INSERT INTO rowself_tbl VALUES (7, 8, 1), (9, 10, -1)");
    assert_eq!(rows(&mut s, "SELECT a FROM rowself_tbl_1"), vec![vec![Datum::Int4(7)]]);
    execute(&mut s, "DROP TABLE rowself_def, rowself_tbl");
}

#[test]
fn check_and_generated_expressions_may_name_their_row_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE cs2 (a int CHECK (a <> ('(5,6)'::cs2).a), b int)");
    execute(&mut s, "CREATE TABLE gs (a int, b int GENERATED ALWAYS AS (a + ('(5,6)'::gs).a) STORED)");
    execute(&mut s, "INSERT INTO cs2 VALUES (1, 2)");
    let refused = s.query("INSERT INTO cs2 VALUES (5, 2)", &[]).map(|_| ()).map_err(|e| e.message.to_string());
    assert_eq!(refused, Err("new row for relation \"cs2\" violates check constraint \"cs2_a_check\"".to_string()));
    execute(&mut s, "INSERT INTO gs (a) VALUES (1)");
    assert_eq!(rows(&mut s, "SELECT b FROM gs"), vec![vec![Datum::Int4(6)]]);
    execute(&mut s, "DROP TABLE cs2, gs");
}
