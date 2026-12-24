//! Statistics and leaky operators, as PostgreSQL 18.6 treats them.

use pgarbor_types::Datum;

fn first_line(s: &mut pgarbor::Session, query: &str) -> String {
    let plan = crate::support::rows(s, &format!("EXPLAIN {query}"));
    let Datum::Text(line) = &plan[0][0] else { panic!("expected text plan") };
    line.clone()
}

#[test]
fn a_users_operator_sees_statistics_only_of_what_its_reader_may_read() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    let setup = [
        "CREATE TABLE t AS SELECT x AS a, 10001 - x AS b FROM generate_series(1,10000) x",
        "CREATE INDEX ON t (abs(a))",
        "VACUUM ANALYZE t",
        "CREATE FUNCTION leak(int, int) RETURNS boolean AS $$begin return $1 < $2; end$$ LANGUAGE plpgsql IMMUTABLE",
        "CREATE OPERATOR <<< (procedure = leak, leftarg = int, rightarg = int, restrict = scalarltsel)",
        "CREATE VIEW v AS SELECT * FROM t WHERE b <<< 5",
        "CREATE ROLE view_security_reader",
        "GRANT SELECT ON v TO view_security_reader",
    ];
    for sql in setup {
        s.simple_query(sql).unwrap();
    }
    assert!(first_line(&mut s, "SELECT * FROM t WHERE abs(a) <<< 5").contains("rows=99 "));
    s.simple_query("SET SESSION AUTHORIZATION view_security_reader").unwrap();
    // The view reads as its owner.
    assert!(first_line(&mut s, "SELECT * FROM v").contains("rows=99 "));
    s.simple_query("RESET SESSION AUTHORIZATION; GRANT SELECT (a, b) ON t TO view_security_reader; SET SESSION AUTHORIZATION view_security_reader").unwrap();
    assert!(first_line(&mut s, "SELECT * FROM t WHERE b <<< 5").contains("rows=99 "));
    // Column grants do not open the statistics of an expression.
    assert!(first_line(&mut s, "SELECT * FROM t WHERE abs(a) <<< 5").contains("rows=5000 "));
}

#[test]
fn users_operators_are_estimated_by_their_estimators() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TYPE color AS ENUM ('red', 'blue', 'green')",
        "CREATE TABLE t3 (id int, c color)",
        "INSERT INTO t3 SELECT g, CASE WHEN g % 2 = 0 THEN 'red' WHEN g % 4 = 1 THEN 'blue' ELSE 'green' END::color \
         FROM generate_series(1, 10000) g",
        "ANALYZE t3",
        "CREATE FUNCTION ceq(color, color) RETURNS boolean LANGUAGE plpgsql IMMUTABLE AS $$ begin return $1::text = $2::text; end $$",
        "CREATE OPERATOR = (procedure = ceq, leftarg = color, rightarg = color, restrict = eqsel)",
        "CREATE FUNCTION near(int, int) RETURNS boolean LANGUAGE plpgsql IMMUTABLE AS $$ begin return $1 = $2; end $$",
        "CREATE OPERATOR ~~~ (procedure = near, leftarg = int, rightarg = int, restrict = areasel)",
        "CREATE ROLE estimate_reader",
        "GRANT SELECT ON t3 TO estimate_reader",
        "ALTER TABLE t3 ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY seen ON t3 TO estimate_reader USING (id > 0)",
    ] {
        s.simple_query(sql).unwrap();
    }
    assert!(first_line(&mut s, "SELECT * FROM t3 WHERE id ~~~ 5").contains("rows=50 "));
    assert!(first_line(&mut s, "SELECT * FROM t3 WHERE abs(id) ~~~ 5").contains("rows=50 "));
    s.simple_query("SET SESSION AUTHORIZATION estimate_reader").unwrap();
    let listed = first_line(&mut s, "SELECT * FROM t3 WHERE c IN ('red'::color, 'blue'::color)");
    assert!(listed.contains("rows=6666 "), "{listed}");
}

#[test]
fn a_policy_bars_statistics_and_a_childs_are_read_by_the_privileges_on_its_parent() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE FUNCTION same(int, int) RETURNS boolean LANGUAGE plpgsql IMMUTABLE AS $$ begin return $1 = $2; end $$",
        "CREATE OPERATOR === (procedure = same, leftarg = int, rightarg = int, restrict = eqsel)",
        "CREATE TABLE p (a int, c int)",
        "INSERT INTO p SELECT x, CASE WHEN x % 2 = 0 THEN 7 ELSE x END FROM generate_series(1, 10000) x",
        "CREATE TABLE ch () INHERITS (p)",
        "INSERT INTO ch SELECT x, CASE WHEN x % 2 = 0 THEN 7 ELSE x END FROM generate_series(1, 10000) x",
        "ANALYZE p",
        "ANALYZE ch",
        "CREATE ROLE child_reader",
        "GRANT SELECT ON p TO child_reader",
        "SET SESSION AUTHORIZATION child_reader",
    ] {
        s.simple_query(sql).unwrap();
    }
    let plan = crate::support::rows(&mut s, "EXPLAIN SELECT * FROM p WHERE c === 7");
    let appended = first_line(&mut s, "SELECT * FROM p WHERE c === 7");
    assert!(appended.contains("rows=10002 "), "{plan:?}");
    for sql in [
        "RESET SESSION AUTHORIZATION",
        "ALTER TABLE p ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY all_of_it ON p TO child_reader USING (true)",
        "SET SESSION AUTHORIZATION child_reader",
    ] {
        s.simple_query(sql).unwrap();
    }
    // Every value of `c` but 7 is there once, so without the common values each is taken to be as frequent.
    let secured = first_line(&mut s, "SELECT * FROM ONLY p WHERE c === 7");
    assert!(secured.contains("rows=2 "), "{secured}");
}
