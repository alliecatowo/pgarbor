//! The system columns of a table with row security: it is a table like any other to the statement that reads it. Results are
//! those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

const TABLES: &str = "
    CREATE TABLE t (id int PRIMARY KEY, v text, owner text);
    INSERT INTO t VALUES (1, 'a', 'me'), (2, 'b', 'you'), (3, 'c', 'me');
    UPDATE t SET v = 'aa' WHERE id = 1;
    CREATE TABLE w (id int, z text);
    INSERT INTO w VALUES (1, 'w1'), (2, 'w2'), (3, 'w3');
    CREATE TABLE p (id int, v text) PARTITION BY RANGE (id);
    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
    CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20);
    INSERT INTO p VALUES (1, 'a'), (2, 'b'), (11, 'c');
    ALTER TABLE t ENABLE ROW LEVEL SECURITY;
    CREATE POLICY mine ON t USING (owner = 'me');
    ALTER TABLE p ENABLE ROW LEVEL SECURITY;
    CREATE POLICY no_b ON p USING (v <> 'b');
    CREATE ROLE reader;
    GRANT ALL ON t, w, p TO reader";

/// A session of a role that the policies apply to.
fn reader(db: &Database) -> Session {
    let mut s = session(db, "main");
    execute(&mut s, TABLES);
    execute(&mut s, "SET ROLE reader");
    s
}

fn text(s: &mut Session, query: &str) -> String {
    let rows = rows(s, query);
    let words = rows.iter().map(|row| match row.as_slice() {
        [Datum::Text(word)] => word.as_str(),
        other => panic!("expected one text column from {query}: {other:?}"),
    });
    words.collect::<Vec<_>>().join(" ")
}

#[test]
fn a_secured_table_has_system_columns() {
    let db = Database::in_memory().expect("database");
    let mut s = reader(&db);
    for (query, expected) in [
        (
            "SELECT ROW(ctid, tableoid::regclass, xmin IS NULL, xmax = 0, cmin IS NULL, cmax IS NULL, t)::text FROM t ORDER BY id",
            r#"("(0,4)",t,f,t,f,f,"(1,aa,me)") ("(0,3)",t,f,t,f,f,"(3,c,me)")"#,
        ),
        (
            "SELECT ROW(ctid, tableoid::regclass, p)::text FROM p ORDER BY id",
            r#"("(0,1)",p1,"(1,a)") ("(0,1)",p2,"(11,c)")"#,
        ),
        (
            "SELECT ROW(id, ctid)::text FROM t WHERE ctid = '(0,3)'",
            r#"(3,"(0,3)")"#,
        ),
        (
            "SELECT ROW(id, ctid)::text FROM t WHERE ctid = '(0,2)'",
            "",
        ),
        (
            "SELECT ROW(w.id, x.ctid, x.tableoid::regclass)::text FROM w LEFT JOIN t x USING (id) ORDER BY id",
            r#"(1,"(0,4)",t) (2,,) (3,"(0,3)",t)"#,
        ),
        (
            "SELECT ROW(w.id, (SELECT x.ctid FROM t x WHERE x.id = w.id))::text FROM w ORDER BY id",
            r#"(1,"(0,4)") (2,) (3,"(0,3)")"#,
        ),
        (
            "SELECT ROW(w.id, l.ctid)::text FROM w, LATERAL (SELECT t.ctid FROM t WHERE t.id = w.id) l ORDER BY id",
            r#"(1,"(0,4)") (3,"(0,3)")"#,
        ),
        (
            "SELECT ROW(ctid, tableoid::regclass, id)::text FROM p ORDER BY id FOR UPDATE",
            r#"("(0,1)",p1,1) ("(0,1)",p2,11)"#,
        ),
        (
            "SELECT ROW(count(ctid), max(tableoid::regclass::text))::text FROM t",
            "(2,t)",
        ),
        (
            "SELECT ctid::text FROM t TABLESAMPLE BERNOULLI (100) ORDER BY id",
            "(0,4) (0,3)",
        ),
    ] {
        assert_eq!(text(&mut s, query), expected, "{query}");
    }
}

#[test]
fn a_sub_select_has_none() {
    let db = Database::in_memory().expect("database");
    let mut s = reader(&db);
    let error = s.simple_query("SELECT ctid FROM (SELECT * FROM t) q").expect_err("no such column");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("42703", "column \"ctid\" does not exist"));
}

/// No column has the privilege for them, so the table must.
#[test]
fn system_columns_need_the_privilege_on_the_table() {
    let db = Database::in_memory().expect("database");
    let mut s = reader(&db);
    execute(&mut s, "RESET ROLE; REVOKE ALL ON t, w FROM reader; GRANT SELECT (id, v), UPDATE (v) ON t TO reader; SET ROLE reader");
    assert_eq!(text(&mut s, "SELECT v FROM t WHERE id = 1 FOR UPDATE"), "aa");
    for query in [
        "SELECT ctid FROM t",
        "SELECT id FROM t WHERE xmin IS NOT NULL",
        "SELECT id FROM t ORDER BY tableoid",
        "UPDATE t SET v = 'c' WHERE ctid = '(0,3)'",
        "UPDATE t SET v = 'c' WHERE id = 1 RETURNING ctid",
    ] {
        let error = s.simple_query(query).expect_err(query);
        assert_eq!((error.sqlstate.code(), error.message.as_str()), ("42501", "permission denied for table t"), "{query}");
    }
}
