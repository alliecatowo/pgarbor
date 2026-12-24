//! A hashed sub-plan answers across types, and is built again when a parameter from further out changes. Expected
//! values come from PostgreSQL 18.7.
use crate::support::{execute, session};
use pgarbor::{Database, Session, StatementResult};

#[test]
fn a_hash_table_follows_outer_parameters_and_types() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE o (h int)");
    execute(&mut s, "INSERT INTO o VALUES (1), (2)");
    execute(&mut s, "CREATE TABLE i (v int2)");
    execute(&mut s, "INSERT INTO i VALUES (1), (2), (NULL)");
    execute(&mut s, "CREATE TABLE n (x bigint)");
    execute(&mut s, "INSERT INTO n VALUES (1), (2), (70000)");
    let sql = "SELECT concat_ws(':', o.h, s.x, s.hit, coalesce(s.miss::text, '-')) FROM o CROSS JOIN LATERAL \
               (SELECT n.x, n.x IN (SELECT v FROM i WHERE v <= o.h) AS hit, n.x NOT IN (SELECT v FROM i WHERE v <= o.h OR v IS NULL) AS miss, \
               random() AS r FROM n) s ORDER BY 1";
    let explain = s.simple_query(&format!("EXPLAIN (COSTS OFF) {sql}")).expect("explain");
    let StatementResult::Rows { rows: plan, .. } = &explain[0].result else { panic!("rows") };
    let plan: String = plan.iter().map(|r| r[0].as_str().unwrap_or("")).collect();
    assert!(plan.contains("hashed SubPlan 1") && plan.contains("hashed SubPlan 2"), "{plan}");
    let out = s.simple_query(sql).expect("query");
    let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("rows") };
    let got: Vec<_> = rows.iter().map(|r| r[0].as_str().unwrap_or("")).collect();
    assert_eq!(got, ["1:1:t:false", "1:2:f:-", "1:70000:f:-", "2:1:t:false", "2:2:t:false", "2:70000:f:-"]);
}

#[test]
fn an_operator_that_is_only_named_equals_is_called() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE OPERATOR public.= (LEFTARG = int4, RIGHTARG = int8, FUNCTION = int48ne)");
    execute(&mut s, "CREATE TABLE u (k int)");
    execute(&mut s, "INSERT INTO u VALUES (1), (2)");
    assert_eq!(text(&mut s, "SELECT concat(k, ':', k OPERATOR(public.=) ANY (SELECT 1::int8)) FROM u"), ["1:f", "2:t"]);
}

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).expect("query");
    let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("rows") };
    rows.iter().map(|r| r[0].as_str().unwrap_or("").to_owned()).collect()
}

#[test]
fn a_parameter_that_is_equal_but_not_the_same_builds_the_table_again() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x float8, n numeric, i int)");
    execute(&mut s, "INSERT INTO t VALUES (0, 1.0, 1), ('-0', 1.00, 2), ('NaN', 'NaN', 3), (NULL, NULL, 4), (1, 2, 5)");
    execute(&mut s, "CREATE TABLE u (k int)");
    execute(&mut s, "INSERT INTO u VALUES (1), (2)");
    for tested in ["'-0'::text IN (SELECT t.x::text FROM u)", "'1.00'::text IN (SELECT t.n::text FROM u)"] {
        let sql = format!("SELECT concat(i, ':', (SELECT count(*) FROM u WHERE {tested})) FROM t");
        assert_eq!(text(&mut s, &sql), ["1:0", "2:2", "3:0", "4:0", "5:0"], "{tested}");
    }
}

#[test]
fn a_volatile_hashed_sub_select_runs_again_for_every_rescan_of_its_query() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE u (k int)");
    execute(&mut s, "INSERT INTO u VALUES (1), (2), (3)");
    execute(&mut s, "CREATE TABLE t (i int, x int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 100), (2, 100), (3, 100), (2, 100)");
    execute(&mut s, "CREATE SEQUENCE sq");
    let sql = "SELECT concat((SELECT count(*) FROM u WHERE u.k IN (SELECT nextval('sq')::int FROM u WHERE t.x > 0))) FROM t";
    assert_eq!(text(&mut s, sql), ["3", "0", "0", "0"]);
    assert_eq!(text(&mut s, "SELECT concat(currval('sq'))"), ["12"]);
}
