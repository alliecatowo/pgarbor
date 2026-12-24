//! Expressions that EXPLAIN reads by position, and columns of generated values that change type. Every expected line is
//! recorded from PostgreSQL 18.6.
use crate::support::*;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    let text = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line)) => line.to_string(),
        other => panic!("not a plan line: {other:?}"),
    };
    rows(s, sql).into_iter().map(text).collect()
}

#[test]
fn conflict_filter_names_the_proposed_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE it(key int4, fruit text); CREATE UNIQUE INDEX it_key_idx ON it(key)");
    let plan = lines(
        &mut s,
        "EXPLAIN (COSTS OFF) INSERT INTO it VALUES (0,'B') ON CONFLICT (key) DO UPDATE SET fruit = excluded.fruit \
         WHERE excluded.fruit != 'E'",
    );
    assert_eq!(
        plan,
        [
            "Insert on it",
            "  Conflict Resolution: UPDATE",
            "  Conflict Arbiter Indexes: it_key_idx",
            "  Conflict Filter: (excluded.fruit <> 'E'::text)",
            "  ->  Result",
        ]
    );
}

#[test]
fn members_of_a_partitioned_table_use_the_names_of_the_query() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE part(a int, b int) PARTITION BY LIST (a);
         CREATE TABLE part_p1 PARTITION OF part FOR VALUES IN (1);
         CREATE TABLE part_rev(b int, c int, a int);
         ALTER TABLE part_rev DROP COLUMN c;
         ALTER TABLE part ATTACH PARTITION part_rev FOR VALUES IN (3)",
    );
    assert_eq!(
        lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM part p(x)"),
        [
            "Append",
            "  ->  Seq Scan on public.part_p1 p_1",
            "        Output: p_1.x, p_1.b",
            "  ->  Seq Scan on public.part_rev p_2",
            "        Output: p_2.x, p_2.b",
        ]
    );
}

#[test]
fn a_generated_column_changes_type_but_takes_no_using() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g(a int, x int GENERATED ALWAYS AS (a * 2) STORED); INSERT INTO g(a) VALUES (3)");
    execute(&mut s, "ALTER TABLE g ALTER COLUMN x TYPE numeric");
    assert_eq!(rows(&mut s, "SELECT x::text FROM g"), [[Datum::Text("6".into())]]);
    let error = s.simple_query("ALTER TABLE g ALTER COLUMN x TYPE boolean USING x <> 0").expect_err("USING");
    assert_eq!(error.message, "cannot specify USING when altering type of generated column");
}
