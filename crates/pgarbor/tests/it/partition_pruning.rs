//! Partitions that cannot have the rows a query asks for are not read: plans and rows of PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

fn text(s: &mut Session, query: &str) -> Vec<String> {
    let line = |r: &Vec<Datum>| match &r[0] {
        Datum::Text(line) => line.clone(),
        other => panic!("expected text: {other:?}"),
    };
    rows(s, query).iter().map(line).collect()
}

/// The tables a query of `table` reads.
fn read(s: &mut Session, table: &str, condition: &str) -> Vec<String> {
    let lines = text(s, &format!("EXPLAIN (COSTS OFF) SELECT * FROM {table} WHERE {condition}"));
    let of_line = |l: &String| l.split_once("Seq Scan on ").and_then(|(_, t)| t.split(' ').next().map(str::to_string));
    lines.iter().filter_map(of_line).collect()
}

fn open() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE li(a int, b text) PARTITION BY LIST (a);
         CREATE TABLE li1 PARTITION OF li FOR VALUES IN (1, 9);
         CREATE TABLE li2 PARTITION OF li FOR VALUES IN (2, NULL);
         CREATE TABLE li3 PARTITION OF li FOR VALUES IN (5);
         CREATE TABLE lid PARTITION OF li DEFAULT;
         INSERT INTO li SELECT CASE WHEN i = 11 THEN NULL ELSE i END, 'x' || i FROM generate_series(0, 12) i;
         CREATE TABLE ra(a int, b int) PARTITION BY RANGE (a, b);
         CREATE TABLE ra1 PARTITION OF ra FOR VALUES FROM (MINVALUE, MINVALUE) TO (5, 5);
         CREATE TABLE ra2 PARTITION OF ra FOR VALUES FROM (5, 5) TO (5, 20);
         CREATE TABLE ra3 PARTITION OF ra FOR VALUES FROM (5, 20) TO (10, MINVALUE);
         CREATE TABLE ra4 PARTITION OF ra FOR VALUES FROM (10, MINVALUE) TO (MAXVALUE, MAXVALUE);
         CREATE TABLE ha(a int, b text) PARTITION BY HASH (a, b);
         CREATE TABLE ha0 PARTITION OF ha FOR VALUES WITH (MODULUS 3, REMAINDER 0);
         CREATE TABLE ha1 PARTITION OF ha FOR VALUES WITH (MODULUS 3, REMAINDER 1);
         CREATE TABLE ha2 PARTITION OF ha FOR VALUES WITH (MODULUS 3, REMAINDER 2)",
    )
    .expect("setup");
    (db, s)
}

#[test]
fn bounds_that_contradict_the_conditions_leave_partitions_out() {
    let (_db, mut s) = open();
    for (table, condition, expected) in [
        ("li", "a = 1", "li1"),
        ("li", "a = 9", "li1"),
        ("li", "a = 7", "lid"),
        ("li", "a IS NULL", "li2"),
        ("li", "a IS NOT NULL", "li1 li2 li3 lid"),
        ("li", "a > 2 AND a < 8", "li3 lid"),
        ("li", "a < 2", "li1 lid"),
        ("li", "a IN (1, 5)", "li1 li3"),
        ("li", "a IN (3, 4)", "lid"),
        ("li", "a = 1 OR a = 5", "li1 li3"),
        ("li", "a = 1 AND b = 'x1'", "li1"),
        ("li", "a <> 1", "li1 li2 li3 lid"),
        ("li", "a = 1 AND a = 2", ""),
        ("li", "NOT a = 1", "li1 li2 li3 lid"),
        ("li", "a = 5::bigint", "li3"),
        ("li", "5 = a", "li3"),
        ("li", "a >= 9", "li1 lid"),
        ("li", "a = ANY ('{2,NULL}')", "li2"),
        ("li", "a IS NULL OR a = 5", "li2 li3"),
        ("li", "a = 1 AND a IS NULL", ""),
        ("li", "false", ""),
        ("li", "a::text = '1'", "li1 li2 li3 lid"),
        ("ra", "a = 5", "ra1 ra2 ra3"),
        ("ra", "a = 5 AND b = 5", "ra2"),
        ("ra", "a = 5 AND b < 5", "ra1"),
        ("ra", "a = 5 AND b >= 20", "ra3"),
        ("ra", "a < 5", "ra1"),
        ("ra", "a <= 5", "ra1 ra2 ra3"),
        ("ra", "a > 5", "ra3 ra4"),
        ("ra", "a >= 10", "ra3 ra4"),
        ("ra", "a > 10", "ra4"),
        ("ra", "a = 9", "ra3"),
        ("ra", "a = 10", "ra4"),
        ("ra", "b = 30", "ra1 ra2 ra3 ra4"),
        ("ra", "a = 5 AND b BETWEEN 6 AND 19", "ra2"),
        ("ra", "a > 3 AND a < 5", "ra1"),
        ("ra", "a IN (5, 12) AND b = 19", "ra1 ra2 ra3 ra4"),
        ("ra", "a = 5 AND b IS NULL", ""),
        ("ra", "a IS NULL", ""),
        ("ra", "a = 1 OR (a = 5 AND b = 33)", "ra1 ra3"),
        ("ra", "10 > a", "ra1 ra2 ra3"),
        ("ra", "a < 10 AND b > 0", "ra1 ra2 ra3"),
        ("ha", "a = 1", "ha0 ha1 ha2"),
        ("ha", "a = 1 AND b = 'h1'", "ha0"),
        ("ha", "a IN (1, 2, 3) AND b = 'h2'", "ha0 ha1 ha2"),
        ("ha", "a IS NULL AND b = 'n'", "ha0"),
        ("ha", "a > 3 AND b = 'h1'", "ha0 ha1 ha2"),
        ("ha", "a = 7 AND b IN ('h3', 'h1')", "ha0 ha1 ha2"),
        ("ha", "a = 1 AND b = 'h1' OR a = 2 AND b = 'h2'", "ha0 ha2"),
    ] {
        assert_eq!(read(&mut s, table, condition).join(" "), expected, "{table}: {condition}");
    }
    assert_eq!(rows(&mut s, "SELECT b FROM li WHERE a IS NULL OR a = 5 ORDER BY b"), [[Datum::text("x11".to_string())], [Datum::text("x5".to_string())]]);
}

#[test]
fn a_statement_names_the_partitions_it_changes() {
    let (_db, mut s) = open();
    assert_eq!(
        text(&mut s, "EXPLAIN (COSTS OFF) UPDATE li SET b = 'n' WHERE a = 1"),
        ["Update on li", "  Update on li1 li_1", "  ->  Seq Scan on li1 li_1", "        Filter: (a = 1)"]
    );
    assert_eq!(
        text(&mut s, "EXPLAIN (COSTS OFF) UPDATE ra SET b = 1 WHERE false"),
        ["Update on ra", "  ->  Result", "        One-Time Filter: false"]
    );
}

#[test]
fn rows_of_partitions_can_be_locked() {
    let (_db, mut s) = open();
    let text = |t: &str| Datum::text(t.to_string());
    assert_eq!(rows(&mut s, "SELECT * FROM li WHERE a = 7 FOR UPDATE"), [[Datum::Int4(7), text("x7")]]);
    let several = rows(&mut s, "SELECT * FROM li WHERE a < 3 ORDER BY a FOR SHARE");
    assert_eq!(several, [[Datum::Int4(0), text("x0")], [Datum::Int4(1), text("x1")], [Datum::Int4(2), text("x2")]]);
}

/// A non-strict operator may match a NULL, so `= ANY (ARRAY[NULL])` keeps every partition, as PostgreSQL
/// has it: the operator is called for each row and returns true for the NULL.
#[test]
fn a_non_strict_operator_keeps_partitions_for_a_null_array_element() {
    let (_db, mut s) = open();
    s.simple_query(
        "CREATE FUNCTION fix207_eqnull(int, int) RETURNS bool LANGUAGE sql AS 'SELECT $1 = $2 OR $2 IS NULL';
         CREATE OPERATOR public.=== (leftarg = int, rightarg = int, procedure = fix207_eqnull);
         CREATE TABLE nn(key int) PARTITION BY LIST (key);
         CREATE TABLE nn1 PARTITION OF nn FOR VALUES IN (1);
         CREATE TABLE nn2 PARTITION OF nn FOR VALUES IN (2);
         INSERT INTO nn VALUES (1), (2)",
    )
    .expect("setup");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM nn WHERE key OPERATOR(public.===) ANY (ARRAY[NULL::int])"), vec!["2"]);
}

/// A clause that does not name the partition key constrains no partition, so `nextval(...) = ANY (empty)`
/// prunes nothing: every row evaluates it, and the sequence ends at 2 as PostgreSQL 18.6 has it.
#[test]
fn an_empty_any_off_the_key_prunes_no_partition() {
    let (_db, mut s) = open();
    s.simple_query(
        "CREATE SEQUENCE sq;
         CREATE TABLE pe(key int) PARTITION BY LIST (key);
         CREATE TABLE pe1 PARTITION OF pe FOR VALUES IN (1);
         CREATE TABLE pe2 PARTITION OF pe FOR VALUES IN (2);
         INSERT INTO pe VALUES (1), (2)",
    )
    .expect("setup");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pe WHERE nextval('sq') = ANY (ARRAY[]::bigint[])"), vec!["0"]);
    assert_eq!(text(&mut s, "SELECT last_value::text FROM sq"), vec!["2"]);
}

/// Rows and partitions of PostgreSQL 18.7 (18.6 lost rows here): a prefix of a multi-column range key must keep every
/// partition whose bounds hold rows with that prefix, including the one that a bound with the prefix does not end.
#[test]
fn a_prefix_of_a_range_key_keeps_the_partitions_between_its_bounds() {
    let (_db, mut s) = open();
    s.simple_query(
        "CREATE TABLE mc(a int, b int) PARTITION BY RANGE (a, b);
         CREATE TABLE mc1 PARTITION OF mc FOR VALUES FROM (1, 4) TO (1, 7);
         CREATE TABLE mc2 PARTITION OF mc FOR VALUES FROM (1, 7) TO (3, 8);
         CREATE TABLE mc3 PARTITION OF mc FOR VALUES FROM (4, 8) TO (6, 9);
         CREATE TABLE mcd PARTITION OF mc DEFAULT;
         INSERT INTO mc SELECT a, b FROM generate_series(-1, 8) a, generate_series(0, 10) b",
    )
    .expect("setup");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM mc WHERE a <= 1"), vec!["33"]);
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM mc WHERE a < 1"), vec!["22"]);
    assert_eq!(read(&mut s, "mc", "a <= 1"), vec!["mc1", "mc2", "mcd"]);
}

/// Rows of PostgreSQL 18.7 for a range key with MAXVALUE in a bound and a DEFAULT partition: the default partition is
/// scanned for the values that no bound covers, and not for the values that a MAXVALUE bound covers.
#[test]
fn a_default_partition_next_to_a_maxvalue_bound_keeps_its_rows() {
    let (_db, mut s) = open();
    s.simple_query(
        "CREATE TABLE md(a int, b int) PARTITION BY RANGE (a, b);
         CREATE TABLE md1 PARTITION OF md FOR VALUES FROM (13, 0) TO (19, MAXVALUE);
         CREATE TABLE mdd PARTITION OF md DEFAULT;
         INSERT INTO md SELECT a, b FROM generate_series(10, 35) a, generate_series(-10, 10) b",
    )
    .expect("setup");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM md WHERE a = 32 AND b >= -7"), vec!["18"]);
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM md WHERE a >= 19 AND b >= 5"), vec!["102"]);
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM md WHERE a <= 13 AND b <= 7"), vec!["72"]);
}
