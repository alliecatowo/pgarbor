//! `FOR UPDATE / SHARE` locks the rows that the sub-selects and views of a query read. What another session finds locked,
//! and the errors, are those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

const TABLES: &str = "
    CREATE TABLE p (id int, v text, k int) PARTITION BY RANGE (id);
    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
    CREATE TABLE p2 (k int, v text, id int);
    ALTER TABLE p ATTACH PARTITION p2 FOR VALUES FROM (10) TO (20);
    INSERT INTO p VALUES (1, 'a', 1), (2, 'b', 1), (11, 'c', 1), (12, 'd', 2);
    CREATE TABLE j (id int PRIMARY KEY, w text, k int);
    INSERT INTO j VALUES (1, 'j1', 1), (2, 'j2', 1), (11, 'j11', 1), (12, 'j12', 2);
    CREATE VIEW pv AS SELECT id, upper(v) AS up, k FROM p WHERE k = 1;
    CREATE VIEW nested AS SELECT pv.id, up, w FROM pv JOIN j USING (id);
    CREATE VIEW grouped AS SELECT k, count(*) FROM p GROUP BY k;
    CREATE VIEW both_tables AS SELECT id FROM p UNION ALL SELECT id FROM j;
    CREATE VIEW two AS SELECT id FROM p ORDER BY id LIMIT 2;
    CREATE VIEW counted AS SELECT count(*) FROM generate_series(1, 3)";

/// The one text column of `query`, a row per word.
fn text(s: &mut Session, query: &str) -> String {
    let rows = rows(s, query);
    let words = rows.iter().map(|row| match row.as_slice() {
        [Datum::Text(word)] => word.as_str(),
        other => panic!("expected one text column from {query}: {other:?}"),
    });
    words.collect::<Vec<_>>().join(" ")
}

fn refused(s: &mut Session, query: &str) -> (String, String) {
    let error = s.simple_query(query).expect_err(query);
    (error.sqlstate.code().to_string(), error.message.clone())
}

/// The rows of each query, and the ids that are then still free in `p` and in `j`.
#[test]
fn rows_of_sub_selects_and_views_are_locked() {
    let db = Database::in_memory().expect("database");
    let mut a = session(&db, "main");
    execute(&mut a, TABLES);
    let mut b = session(&db, "main");
    for (query, expected, free_in_p, free_in_j) in [
        (
            "SELECT ROW(q.id, w)::text FROM (SELECT * FROM p WHERE k = 1) q JOIN j ON j.id = q.id AND w <> 'j2' ORDER BY q.id FOR UPDATE",
            "(1,j1) (11,j11)",
            "2 12",
            "2 12",
        ),
        (
            "SELECT ROW(q.id, j.id)::text FROM (SELECT id FROM p) q JOIN j USING (id) WHERE id < 3 ORDER BY id FOR UPDATE OF q",
            "(1,1) (2,2)",
            "11 12",
            "1 2 11 12",
        ),
        (
            "SELECT ROW(q.id, w)::text FROM (SELECT * FROM p WHERE k = 1) q LEFT JOIN j ON j.id = q.id + 1 WHERE q.id < 3 ORDER BY q.id FOR UPDATE OF q",
            "(1,j2) (2,)",
            "11 12",
            "1 2 11 12",
        ),
        (
            "SELECT ROW(x, y)::text FROM (SELECT a + 1 AS x, b AS y FROM (SELECT id AS a, v AS b FROM p WHERE k = 1) i WHERE a > 1) o WHERE x < 12 FOR UPDATE",
            "(3,b)",
            "1 11 12",
            "1 2 11 12",
        ),
        (
            "SELECT ROW(q, (q).v)::text FROM (SELECT id, v FROM p) q WHERE q.id = 1 FOR UPDATE",
            r#"("(1,a)",a)"#,
            "2 11 12",
            "1 2 11 12",
        ),
        (
            "SELECT ROW(j.id, l.v)::text FROM j, LATERAL (SELECT v FROM p WHERE p.id = j.id AND p.k = j.k) l WHERE j.id > 2 ORDER BY j.id FOR UPDATE",
            "(11,c) (12,d)",
            "1 2",
            "1 2",
        ),
        (
            "SELECT id::text FROM (SELECT * FROM p WHERE EXISTS (SELECT FROM j WHERE j.id = p.id AND w = 'j1')) q FOR UPDATE",
            "1",
            "2 11 12",
            "1 2 11 12",
        ),
        (
            "SELECT id::text FROM (SELECT * FROM p ORDER BY id LIMIT 2) q WHERE id = 1 FOR UPDATE",
            "1",
            "11 12",
            "1 2 11 12",
        ),
        (
            "SELECT id::text FROM (SELECT * FROM p FOR UPDATE) q WHERE id = 1",
            "1",
            "2 11 12",
            "1 2 11 12",
        ),
        (
            "SELECT ROW(nested.*)::text FROM nested WHERE id > 1 ORDER BY id FOR UPDATE",
            "(2,B,j2) (11,C,j11)",
            "1 12",
            "1 12",
        ),
        (
            "SELECT id::text FROM two WHERE id = 2 FOR UPDATE",
            "2",
            "11 12",
            "1 2 11 12",
        ),
        (
            "SELECT id::text FROM both_tables WHERE id = 1 FOR UPDATE",
            "1 1",
            "1 2 11 12",
            "1 2 11 12",
        ),
        (
            "SELECT count::text FROM counted FOR UPDATE",
            "3",
            "1 2 11 12",
            "1 2 11 12",
        ),
        (
            "SELECT column1::text FROM (VALUES (1), (2)) q FOR UPDATE OF q",
            "1 2",
            "1 2 11 12",
            "1 2 11 12",
        ),
        (
            "WITH c AS (SELECT * FROM p) SELECT j.id::text FROM j JOIN c USING (id) WHERE id = 1 FOR UPDATE",
            "1",
            "1 2 11 12",
            "2 11 12",
        ),
    ] {
        execute(&mut a, "BEGIN");
        assert_eq!(text(&mut a, query), expected, "{query}");
        for (table, free) in [("p", free_in_p), ("j", free_in_j)] {
            let unlocked = format!("SELECT id::text FROM {table} ORDER BY {table}.id FOR UPDATE SKIP LOCKED");
            assert_eq!(text(&mut b, &unlocked), free, "{table} after {query}");
        }
        execute(&mut a, "ROLLBACK");
    }
}

#[test]
fn rows_that_cannot_be_locked_are_refused() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    for (query, message) in [
        ("SELECT * FROM grouped FOR UPDATE", "FOR UPDATE is not allowed with GROUP BY clause"),
        ("SELECT * FROM (SELECT * FROM grouped) q FOR KEY SHARE", "FOR KEY SHARE is not allowed with GROUP BY clause"),
        ("SELECT * FROM (SELECT count(*) FROM generate_series(1, 3)) q FOR UPDATE", "FOR UPDATE is not allowed with aggregate functions"),
        ("SELECT * FROM (SELECT id FROM p UNION SELECT id FROM j) q FOR SHARE", "FOR SHARE is not allowed with UNION/INTERSECT/EXCEPT"),
        ("SELECT * FROM (SELECT DISTINCT id FROM p) q FOR UPDATE OF q", "FOR UPDATE is not allowed with DISTINCT clause"),
        ("SELECT * FROM (SELECT row_number() OVER () FROM p) q FOR UPDATE", "FOR UPDATE is not allowed with window functions"),
        ("SELECT * FROM (SELECT generate_series(1, 2) FROM p) q FOR UPDATE", "FOR UPDATE is not allowed with set-returning functions in the target list"),
        ("SELECT * FROM generate_series(1, 2) g FOR UPDATE OF g", "FOR UPDATE cannot be applied to a function"),
        ("SELECT * FROM p LEFT JOIN j USING (id) FOR UPDATE", "FOR UPDATE cannot be applied to the nullable side of an outer join"),
        ("SELECT * FROM p LEFT JOIN (SELECT * FROM j) q USING (id) FOR NO KEY UPDATE OF q", "FOR NO KEY UPDATE cannot be applied to the nullable side of an outer join"),
        ("SELECT * FROM p RIGHT JOIN j USING (id) FOR SHARE OF p", "FOR SHARE cannot be applied to the nullable side of an outer join"),
        ("SELECT * FROM p FULL JOIN j USING (id) FOR UPDATE OF j", "FOR UPDATE cannot be applied to the nullable side of an outer join"),
    ] {
        assert_eq!(refused(&mut s, query), ("0A000".to_string(), message.to_string()), "{query}");
    }
    // The condition makes it an inner join.
    assert_eq!(text(&mut s, "SELECT w FROM p LEFT JOIN j USING (id) WHERE w = 'j2' FOR UPDATE"), "j2");
}

/// The user needs UPDATE on the view, and the owner of the view on its table.
#[test]
fn locks_through_a_view_need_the_privileges_of_its_owner() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "
        CREATE ROLE owner; CREATE ROLE reader; GRANT CREATE ON SCHEMA public TO owner;
        CREATE TABLE t (id int, v text);
        INSERT INTO t VALUES (1, 'a');
        CREATE VIEW tv AS SELECT * FROM t;
        ALTER VIEW tv OWNER TO owner;
        GRANT SELECT ON t TO owner;
        GRANT SELECT ON t, tv TO reader;
        SET ROLE reader");
    let denied = |what: &str| ("42501".to_string(), format!("permission denied for {what}"));
    let lock = "SELECT v FROM tv FOR UPDATE";
    assert_eq!(text(&mut s, "SELECT v FROM tv"), "a");
    assert_eq!(refused(&mut s, lock), denied("view tv"));
    execute(&mut s, "RESET ROLE; GRANT UPDATE (v) ON tv TO reader; SET ROLE reader");
    assert_eq!(refused(&mut s, lock), denied("table t"));
    execute(&mut s, "RESET ROLE; GRANT UPDATE ON t TO owner; SET ROLE reader");
    assert_eq!(text(&mut s, lock), "a");
    assert_eq!(refused(&mut s, "SELECT v FROM (SELECT * FROM t) q FOR UPDATE"), denied("table t"));
}
