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

/// Sub-queries of conditions become semijoins and antijoins; each query has the same rows as in PostgreSQL 18.6.
#[test]
fn conditions_with_sub_queries_are_joins() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE few(k int, n text);
         INSERT INTO few VALUES (5, 'a'), (77, 'b'), (9000, 'c'), (20000, 'd'), (NULL, 'e');
         CREATE TABLE o(id int PRIMARY KEY, k int, v int);
         INSERT INTO o SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE i % 40 END, i FROM generate_series(1, 200) i;
         CREATE TABLE l(o int, q int, s text);
         INSERT INTO l SELECT i % 150, i % 9, 's' || i % 4 FROM generate_series(1, 600) i;
         ANALYZE few; ANALYZE o; ANALYZE l",
    )
    .expect("setup");
    shows(
        &mut s,
        "",
        "SELECT * FROM o WHERE NOT EXISTS (SELECT * FROM l WHERE l.o = o.id AND l.q > 6)",
        &[
            "Hash Anti Join",
            "  Hash Cond: (o.id = l.o)",
            "  ->  Seq Scan on o",
            "  ->  Hash",
            "        ->  Seq Scan on l",
            "              Filter: (q > 6)",
        ],
    );
    for (condition, expected) in [
        ("EXISTS (SELECT * FROM l WHERE l.o = o.id AND l.q > 6)", (100, 7500)),
        ("NOT EXISTS (SELECT * FROM l WHERE l.o = o.id AND o.v > 50)", (101, 10200)),
        ("EXISTS (SELECT * FROM l WHERE l.o < o.id AND l.q = o.k)", (37, 3389)),
        ("k IN (SELECT q FROM l) AND v > 20", (32, 3363)),
        ("(k, id) IN (SELECT q, o FROM l)", (15, 1019)),
        ("k < ANY (SELECT q FROM l WHERE s = 's1')", (35, 3120)),
        ("EXISTS (SELECT 1 FROM l WHERE l.o = o.id AND EXISTS (SELECT 1 FROM few WHERE few.k = l.q))", (50, 3775)),
        ("EXISTS (SELECT 1 FROM l WHERE l.o = o.id AND NOT EXISTS (SELECT 1 FROM few WHERE few.k = l.q AND few.n = 'a'))", (149, 11175)),
        ("EXISTS (SELECT 1 FROM l LEFT JOIN few ON few.k = l.q WHERE l.o = o.id AND few.k IS NULL)", (149, 11175)),
        ("id IN (SELECT o FROM l GROUP BY o HAVING count(*) > 3)", (149, 11175)),
    ] {
        let found = rows(&mut s, &format!("SELECT count(*), sum(id) FROM o WHERE {condition}"));
        assert_eq!(found, [[Datum::Int8(expected.0), Datum::Int8(expected.1)]], "{condition}");
    }
}

#[test]
fn a_join_shows_that_its_inner_rows_are_unique() {
    let (_db, mut s) = open();
    let mut plan = |options: &str, query: &str| -> String {
        let lines = rows(&mut s, &format!("EXPLAIN (COSTS OFF{options}) {query}"));
        lines.iter().map(|r| if let Datum::Text(l) = &r[0] { format!("{l}\n") } else { format!("{:?}\n", r[0]) }).collect()
    };
    let unique = "SELECT fact.id, big.b FROM fact JOIN big ON big.a = fact.id";
    let other = "SELECT fact.id, big.a FROM fact JOIN big ON big.b = fact.id";
    assert!(plan(", VERBOSE", unique).contains("\n  Inner Unique: true\n"));
    assert!(!plan("", unique).contains("Inner Unique"));
    assert!(!plan(", VERBOSE", other).contains("Inner Unique"));
}

/// `<>` estimates one minus the `=` estimate, which leaves out the NULLs of both inputs, so either order of
/// the inputs estimates the same rows: PostgreSQL 18.6 gives 985800 for both.
#[test]
fn a_not_equal_join_estimates_the_same_in_either_order() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    s.simple_query(
        "CREATE TABLE na(k int); CREATE TABLE nb(k int);
         INSERT INTO na SELECT g % 7 FROM generate_series(1, 1000) g;
         INSERT INTO nb SELECT CASE WHEN g % 10 = 0 THEN g % 5 ELSE NULL END FROM generate_series(1, 1000) g;
         ANALYZE na; ANALYZE nb",
    )
    .expect("setup");
    for query in ["SELECT * FROM na a JOIN nb b ON a.k <> b.k", "SELECT * FROM nb b JOIN na a ON a.k <> b.k"] {
        let first = match &rows(&mut s, &format!("EXPLAIN {query}"))[0][0] {
            Datum::Text(line) => line.clone(),
            other => panic!("{other:?}"),
        };
        assert!(first.contains("rows=985800 "), "{query}: {first}");
    }
}
