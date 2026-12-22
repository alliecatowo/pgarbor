//! How two tables are joined: what PostgreSQL 18.6 chooses for the same tables and statistics.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

const SETUP: &str = "
    CREATE TABLE big(a int PRIMARY KEY, b int, c text) WITH (autovacuum_enabled = off);
    INSERT INTO big SELECT i, i % 100, 'x' || i FROM generate_series(1, 20000) i;
    CREATE TABLE fact(id int, k int) WITH (autovacuum_enabled = off);
    INSERT INTO fact SELECT i, i % 50 + 1 FROM generate_series(1, 20000) i;
    CREATE TABLE few(k int) WITH (autovacuum_enabled = off);
    INSERT INTO few SELECT i FROM generate_series(1, 10) i;
    CREATE TABLE parts(k int, v int) WITH (autovacuum_enabled = off);
    INSERT INTO parts SELECT i % 3 + 1, i FROM generate_series(1, 9) i;
    ANALYZE big; ANALYZE fact; ANALYZE few; ANALYZE parts";

fn open() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(SETUP).expect("setup");
    (db, s)
}

fn shows(s: &mut Session, options: &str, query: &str, expected: &[&str]) {
    let lines: Vec<String> = rows(s, &format!("EXPLAIN (COSTS OFF{options}) {query}"))
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.clone(),
            other => panic!("expected text: {other:?}"),
        })
        .collect();
    assert_eq!(lines, expected, "{query}");
}

#[test]
fn the_cheapest_join_method_is_taken() {
    let (_db, mut s) = open();
    shows(
        &mut s,
        "",
        "SELECT * FROM fact JOIN big ON big.a = fact.id",
        &["Hash Join", "  Hash Cond: (fact.id = big.a)", "  ->  Seq Scan on fact", "  ->  Hash", "        ->  Seq Scan on big"],
    );
    shows(
        &mut s,
        "",
        "SELECT * FROM few JOIN big ON big.a = few.k",
        &[
            "Merge Join",
            "  Merge Cond: (big.a = few.k)",
            "  ->  Index Scan using big_pkey on big",
            "  ->  Sort",
            "        Sort Key: few.k",
            "        ->  Seq Scan on few",
        ],
    );
    shows(
        &mut s,
        "",
        "SELECT * FROM few LEFT JOIN fact ON few.k = fact.k",
        &["Hash Right Join", "  Hash Cond: (fact.k = few.k)", "  ->  Seq Scan on fact", "  ->  Hash", "        ->  Seq Scan on few"],
    );
    shows(
        &mut s,
        "",
        "SELECT * FROM few x, few y WHERE x.k < y.k",
        &["Nested Loop", "  Join Filter: (x.k < y.k)", "  ->  Seq Scan on few x", "  ->  Materialize", "        ->  Seq Scan on few y"],
    );
}

#[test]
fn rows_found_for_a_value_are_remembered() {
    let (_db, mut s) = open();
    let query = "SELECT * FROM fact JOIN big ON big.a = fact.k";
    shows(
        &mut s,
        ", ANALYZE, TIMING OFF, SUMMARY OFF, BUFFERS OFF",
        query,
        &[
            "Nested Loop (actual rows=20000.00 loops=1)",
            "  ->  Seq Scan on fact (actual rows=20000.00 loops=1)",
            "  ->  Memoize (actual rows=1.00 loops=20000)",
            "        Cache Key: fact.k",
            "        Cache Mode: logical",
            "        Hits: 19950  Misses: 50  Evictions: 0  Overflows: 0  Memory Usage: 6kB",
            "        ->  Index Scan using big_pkey on big (actual rows=1.00 loops=50)",
            "              Index Cond: (a = fact.k)",
            "              Index Searches: 50",
        ],
    );
    let totals = "SELECT count(*), sum(big.b), min(big.c) FROM fact JOIN big ON big.a = fact.k";
    let remembered = rows(&mut s, totals);
    s.simple_query("SET enable_memoize = off").expect("set");
    assert_eq!(rows(&mut s, totals), remembered);
}

#[test]
fn a_nested_loop_checks_the_equalities_itself() {
    let (_db, mut s) = open();
    s.simple_query("SET enable_hashjoin = off; SET enable_mergejoin = off").expect("set");
    let pairs = |s: &mut Session, query: &str| rows(s, query).len();
    assert_eq!(pairs(&mut s, "SELECT x.k, y.v FROM few x JOIN parts y ON x.k = y.k"), 9);
    assert_eq!(pairs(&mut s, "SELECT x.k, y.v FROM few x LEFT JOIN parts y ON x.k = y.k"), 16);
}
