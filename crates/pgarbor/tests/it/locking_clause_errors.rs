//! Errors of FOR UPDATE / SHARE, in the order PostgreSQL finds them. Expectations recorded from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn is_error(s: &mut Session, sql: &str, state: &str, message: &str, position: Option<u32>) {
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str(), e.position), (state, message, position), "{sql}");
}

fn table() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2)");
    (db, s)
}

/// The rest of the query is analysed first, then the clause as a whole, then its names from left to right.
#[test]
fn a_qualified_name_does_not_hide_the_first_error() {
    let (_db, mut s) = table();
    let unqualified = "FOR UPDATE must specify unqualified relation names";
    let missing = "relation \"nosuch\" in FOR UPDATE clause not found in FROM clause";
    is_error(&mut s, "SELECT * FROM t FOR UPDATE OF public.t", "42601", unqualified, Some(31));
    is_error(&mut s, "SELECT nosuch FROM t FOR UPDATE OF public.t", "42703", "column \"nosuch\" does not exist", Some(8));
    let aggregates = "FOR UPDATE is not allowed with aggregate functions";
    is_error(&mut s, "SELECT count(*) FROM t FOR UPDATE OF public.t", "0A000", aggregates, None);
    is_error(&mut s, "SELECT 1 FROM t FOR UPDATE OF nosuch, public.t", "42P01", missing, Some(31));
    is_error(&mut s, "SELECT 1 FROM t FOR UPDATE OF public.t, nosuch", "42601", unqualified, Some(31));
    let dots = "improper qualified name (too many dotted names): a.b.c.d";
    is_error(&mut s, "SELECT 1 FROM t FOR UPDATE OF a.b.C.d", "42601", dots, Some(31));
}

/// A locking clause is refused before an ungrouped column is.
#[test]
fn the_clause_is_checked_before_the_grouping() {
    let (_db, mut s) = table();
    let aggregates = "FOR UPDATE is not allowed with aggregate functions";
    is_error(&mut s, "SELECT id, count(*) FROM t FOR UPDATE", "0A000", aggregates, None);
    let having = "FOR SHARE is not allowed with HAVING clause";
    is_error(&mut s, "SELECT id FROM t HAVING true FOR SHARE", "0A000", having, None);
    let union = "FOR UPDATE is not allowed with UNION/INTERSECT/EXCEPT";
    is_error(&mut s, "WITH w AS (SELECT nosuch) SELECT 1 UNION SELECT 2 FROM t FOR UPDATE", "0A000", union, None);
    is_error(&mut s, "SELECT 1 UNION (SELECT 2 FROM t FOR UPDATE)", "0A000", union, None);
}

#[test]
fn the_kind_of_a_named_item_decides() {
    let (_db, mut s) = table();
    for (from, what, position) in [
        ("generate_series(1,2) j", "a function", 52),
        ("JSON_TABLE('1', '$' COLUMNS (a int PATH '$')) j", "a table function", 77),
        ("(t a JOIN t b USING (id)) j", "a join", 57),
        ("t a JOIN t b USING (id) AS j", "a join", 58),
    ] {
        let sql = format!("SELECT 1 FROM {from} FOR UPDATE OF j");
        is_error(&mut s, &sql, "0A000", &format!("FOR UPDATE cannot be applied to {what}"), Some(position));
    }
    let values = rows(&mut s, "SELECT * FROM (VALUES (1), (2)) x FOR UPDATE OF x");
    assert_eq!(values, [[Datum::Int4(1)], [Datum::Int4(2)]]);
}

/// A locking clause reaches the tables behind views and sub-selects, and locks only the rows the query leaves.
#[test]
fn rows_behind_views_and_sub_selects_are_locked() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, v int)",
        "INSERT INTO t SELECT i, i FROM generate_series(1, 4) i",
        "CREATE TABLE u (id int PRIMARY KEY, t int, w text)",
        "INSERT INTO u VALUES (10, 1, 'a'), (20, 2, 'b'), (30, 3, 'c')",
        "CREATE VIEW jobs AS SELECT id, v * 10 AS prio FROM t WHERE v < 4",
        "CREATE VIEW joined AS SELECT j.id, u.w FROM jobs j JOIN u ON u.t = j.id",
        "CREATE VIEW apart WITH (security_barrier) AS SELECT * FROM t WHERE v > 1",
        "CREATE VIEW looked_up AS SELECT id, (SELECT w FROM u WHERE u.t = t.id) AS w FROM t",
        "CREATE VIEW both_ids AS SELECT id FROM t UNION ALL SELECT id FROM u",
    ] {
        execute(&mut s, sql);
    }
    let mut other = session(&db, "main");
    for (sql, free_t, free_u) in [
        ("SELECT * FROM jobs ORDER BY prio LIMIT 1 FOR UPDATE SKIP LOCKED", "{2,3,4}", "{10,20,30}"),
        ("SELECT * FROM joined WHERE id = 2 FOR UPDATE", "{1,3,4}", "{10,30}"),
        ("SELECT * FROM joined WHERE id = 2 FOR NO KEY UPDATE OF joined", "{1,3,4}", "{10,30}"),
        ("SELECT * FROM jobs j JOIN u ON u.t = j.id WHERE u.id = 30 FOR UPDATE OF j", "{1,2,4}", "{10,20,30}"),
        ("SELECT * FROM jobs j JOIN u ON u.t = j.id WHERE u.id = 30 FOR UPDATE OF u", "{1,2,3,4}", "{10,20}"),
        ("SELECT * FROM apart WHERE id = 3 FOR UPDATE", "{1,2,4}", "{10,20,30}"),
        ("SELECT w FROM looked_up WHERE w = 'b' FOR UPDATE", "{1,3,4}", "{10,20,30}"),
        ("SELECT s FROM (SELECT * FROM t) s WHERE id = 1 FOR UPDATE", "{2,3,4}", "{10,20,30}"),
        ("SELECT * FROM (SELECT * FROM t WHERE id < 3 ORDER BY id DESC LIMIT 1) s FOR UPDATE", "{1,3,4}", "{10,20,30}"),
        ("SELECT * FROM both_ids FOR SHARE", "{1,2,3,4}", "{10,20,30}"),
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, sql);
        for (table, free) in [("t", free_t), ("u", free_u)] {
            let query = format!(
                "SELECT array_agg(id)::text FROM (SELECT id FROM {table} ORDER BY id FOR UPDATE SKIP LOCKED) x"
            );
            assert_eq!(rows(&mut other, &query), [[Datum::Text(free.into())]], "{sql}: {table}");
        }
        execute(&mut s, "ROLLBACK");
    }
    let union = "FOR UPDATE is not allowed with UNION/INTERSECT/EXCEPT";
    let arms = "SELECT * FROM (SELECT id FROM t UNION ALL SELECT id FROM u) s FOR UPDATE";
    is_error(&mut s, arms, "0A000", union, None);
    let grouped = "SELECT * FROM (SELECT v FROM t GROUP BY v) s FOR UPDATE";
    is_error(&mut s, grouped, "0A000", "FOR UPDATE is not allowed with GROUP BY clause", None);
}

#[test]
fn for_read_only_stands_alone() {
    let (_db, mut s) = table();
    for (sql, near, at) in [
        ("SELECT * FROM t FOR UPDATE FOR READ ONLY", "READ", 32),
        ("SELECT * FROM t FOR UPDATE LIMIT 1 FOR READ ONLY", "FOR", 36),
    ] {
        is_error(&mut s, sql, "42601", &format!("syntax error at or near \"{near}\""), Some(at));
    }
}

#[test]
fn returning_takes_select_as_a_column_label() {
    let (_db, mut s) = table();
    execute(&mut s, "CREATE TABLE r (x int)");
    assert_eq!(rows(&mut s, "INSERT INTO r VALUES (1) RETURNING x AS select"), [[Datum::Int4(1)]]);
    assert_eq!(rows(&mut s, "UPDATE r SET x = 2 RETURNING x AS SELECT;"), [[Datum::Int4(2)]]);
    assert_eq!(rows(&mut s, "DELETE FROM r RETURNING x AS select"), [[Datum::Int4(2)]]);
}
