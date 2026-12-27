//! What a constraint proves about the rows of a table. The results are PostgreSQL 18.7's.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn count(s: &mut Session, from: &str) -> Datum {
    rows(s, &format!("SELECT count(*) FROM {from}"))[0][0].clone()
}

/// A row whose value is NULL passes a CHECK, so the CHECK does not prove that there is none.
#[test]
fn a_check_does_not_exclude_the_rows_that_are_null() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int, b int);
        CREATE TABLE ch (CHECK (a > 0)) INHERITS (p);
        INSERT INTO ch VALUES (NULL, 1), (3, 2);
        CREATE TABLE l (a int, b int) PARTITION BY LIST (b);
        CREATE TABLE l1 PARTITION OF l FOR VALUES IN (1);
        ALTER TABLE l1 ADD CHECK (a > 0);
        INSERT INTO l VALUES (NULL, 1), (3, 1)");
    for table in ["p", "l"] {
        for test in ["a IS NULL", "(a > 0) IS NULL", "(a > 0) IS NOT TRUE", "a IS NOT DISTINCT FROM NULL", "a < 0 OR a IS NULL"] {
            assert_eq!(count(&mut s, &format!("{table} WHERE {test}")), Datum::Int8(1), "{table} {test}");
        }
    }
    execute(&mut s, "UPDATE p SET b = 9 WHERE a IS NULL");
    assert_eq!(count(&mut s, "p WHERE b = 9"), Datum::Int8(1));
    execute(&mut s, "DELETE FROM p WHERE a IS NULL");
    assert_eq!(count(&mut s, "p"), Datum::Int8(1));
}

/// NOT VALID says nothing about the rows that were there before.
#[test]
fn a_not_null_that_is_not_valid_keeps_the_null_tests() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE v (a int, b int);
        INSERT INTO v VALUES (NULL, 1), (1, 1);
        ALTER TABLE v ADD CONSTRAINT n NOT NULL a NOT VALID");
    let cases = [
        ("v WHERE a IS NULL", 1),
        ("v WHERE a IS NOT NULL", 1),
        ("v x, v y WHERE x.a IS NULL AND x.b = y.b", 2),
        ("v x, v y WHERE x.a = x.a", 2),
        ("v WHERE a IS NULL AND b IN (SELECT b FROM v)", 1),
    ];
    for (from, n) in cases {
        assert_eq!(count(&mut s, from), Datum::Int8(n), "{from}");
    }
}

/// The children of a table need not have its NO INHERIT constraint.
#[test]
fn a_not_null_that_is_not_inherited_keeps_the_null_tests() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int, b int, CONSTRAINT n NOT NULL a NO INHERIT);
        CREATE TABLE ch () INHERITS (p);
        INSERT INTO ch VALUES (NULL, 1);
        INSERT INTO p VALUES (1, 1)");
    let cases = [
        ("p x, p y WHERE x.a IS NULL AND x.b = y.b", 2),
        ("p x LEFT JOIN p y ON y.b = x.b WHERE x.a IS NULL", 2),
        ("p x, p y WHERE x.a = x.a", 2),
    ];
    for (from, n) in cases {
        assert_eq!(count(&mut s, from), Datum::Int8(n), "{from}");
    }
}

/// The same where the table is read below the top query level.
#[test]
fn a_not_null_that_is_not_inherited_keeps_the_null_tests_below_the_top_level() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (id int, b int, NOT NULL b NO INHERIT);
        CREATE TABLE ch () INHERITS (p);
        INSERT INTO ch VALUES (1, NULL);
        INSERT INTO p VALUES (2, 3);
        CREATE TABLE t (id int);
        INSERT INTO t VALUES (1), (2)");
    let cases = [
        ("(SELECT id FROM p WHERE b IS NOT NULL OFFSET 0) s", 1),
        ("(SELECT id FROM p WHERE b IS NULL UNION ALL SELECT id FROM t) s", 3),
        ("(WITH c AS (SELECT id FROM p WHERE b IS NULL) SELECT * FROM c) s", 1),
        ("t WHERE EXISTS (SELECT 1 FROM p WHERE b IS NULL)", 2),
        ("t WHERE 1 IN (SELECT id FROM p WHERE b IS NULL)", 2),
    ];
    for (from, n) in cases {
        assert_eq!(count(&mut s, from), Datum::Int8(n), "{from}");
    }
    execute(&mut s, "DELETE FROM t USING (SELECT id FROM p WHERE b IS NOT NULL OFFSET 0) s WHERE t.id = s.id");
    assert_eq!(rows(&mut s, "SELECT id FROM t"), [[Datum::Int4(1)]]);
}

/// DETACH CONCURRENTLY leaves the partition constraint as a CHECK unless one that is there says the same. A CHECK that
/// is NULL for a NULL does not say IS NOT NULL.
#[test]
fn detach_concurrently_keeps_nulls_out() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE l (a int) PARTITION BY LIST (a);
        CREATE TABLE l1 PARTITION OF l FOR VALUES IN (1);
        ALTER TABLE l1 ADD CHECK (a = 1);
        CREATE TABLE r (a int) PARTITION BY RANGE (a);
        CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (1) TO (10);
        ALTER TABLE r1 ADD CHECK (a >= 1 AND a < 10)");
    execute(&mut s, "ALTER TABLE l DETACH PARTITION l1 CONCURRENTLY");
    execute(&mut s, "ALTER TABLE r DETACH PARTITION r1 CONCURRENTLY");
    for table in ["l1", "r1"] {
        let error = s.simple_query(&format!("INSERT INTO {table} VALUES (NULL)")).unwrap_err();
        assert_eq!(error.sqlstate.code(), "23514", "{table}: {error:?}");
    }
}

/// ON CONFLICT takes a partial index when the inference WHERE proves its predicate. NOT IN over some values proves
/// IS NOT NULL; over none it is true for a NULL too.
#[test]
fn not_in_proves_is_not_null_for_on_conflict() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE w (a int, b int);
        CREATE UNIQUE INDEX ON w (b) WHERE b IS NOT NULL;
        INSERT INTO w VALUES (1, 1)");
    let insert = |test: &str| format!("INSERT INTO w VALUES (2, 1) ON CONFLICT (b) WHERE {test} DO NOTHING");
    for test in ["b NOT IN (5, 4)", "b >= ALL (ARRAY[5, 0])", "b <> ALL ('{1}'::int[])", "b <> ALL (NULL::int[])"] {
        execute(&mut s, &insert(test));
    }
    for test in ["b <> ALL ('{}'::int[])", "b <> ALL (ARRAY[]::int[])"] {
        assert_eq!(s.simple_query(&insert(test)).expect_err(test).sqlstate.code(), "42P10", "{test}");
    }
    assert_eq!(count(&mut s, "w"), Datum::Int8(1));
}
