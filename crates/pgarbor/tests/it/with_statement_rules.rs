//! WITH queries read from deeper down, over rules and over rows of their own statement, and sub-select columns written
//! alike. The results are those of PostgreSQL 18.6.
use crate::support::*;
use pgarbor::Database;
use pgarbor_types::Datum;

fn text(rows: Vec<Vec<Datum>>) -> String {
    format!("{rows:?}")
}

#[test]
fn an_inlined_with_query_finds_outer_columns_from_a_deeper_sub_select() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE o (n int); INSERT INTO o VALUES (3), (5)");
    let got = rows(&mut s, "SELECT (WITH c(x) AS (VALUES (o.n)) SELECT (SELECT x FROM c)) FROM o ORDER BY 1");
    assert_eq!(got, vec![vec![Datum::Int4(3)], vec![Datum::Int4(5)]]);
}

#[test]
fn the_action_of_an_instead_rule_replaces_a_modifying_with_query() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE y (a int); INSERT INTO y VALUES (1);
         CREATE RULE r AS ON DELETE TO y DO INSTEAD INSERT INTO y VALUES (42) RETURNING *",
    );
    let got = rows(&mut s, "WITH t AS (DELETE FROM y RETURNING *) SELECT * FROM t");
    assert_eq!(got, vec![vec![Datum::Int4(42)]]);
    let got = rows(&mut s, "SELECT a FROM y ORDER BY a");
    assert_eq!(got, vec![vec![Datum::Int4(1)], vec![Datum::Int4(42)]]);
}

#[test]
fn a_row_the_with_query_of_an_update_wrote_first_is_left_alone() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE w (k int UNIQUE, v text); INSERT INTO w VALUES (2, 'old')");
    let got = rows(&mut s, "WITH u AS (UPDATE w SET v = 'cte' RETURNING *) UPDATE w SET v = (SELECT v FROM u) RETURNING *");
    assert!(got.is_empty(), "{}", text(got));
    assert_eq!(rows(&mut s, "SELECT v FROM w"), vec![vec![Datum::Text("cte".into())]]);
}

#[test]
fn volatile_columns_written_alike_are_told_apart() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE q");
    let got = rows(&mut s, "SELECT x, y FROM (SELECT nextval('q') x, nextval('q') y) s");
    assert_eq!(got, vec![vec![Datum::Int8(1), Datum::Int8(2)]]);
}
