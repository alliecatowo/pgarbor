//! Repairs of costed planning: each answer is what PostgreSQL 18.6 gives for the same statements.
mod support;
use pgarbor::{Database, Session};
use support::{execute, seen, session};

fn plan(s: &mut Session, sql: &str) -> String {
    seen(s, sql).split("; ").collect::<Vec<_>>().join("\n")
}

#[test]
fn a_sub_select_in_the_target_list_is_costed() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE a1 (id int primary key, k int, v int); CREATE TABLE b1 (id int, k int, v int)");
    execute(s, "INSERT INTO a1 SELECT g,g%7,g FROM generate_series(1,50) g; INSERT INTO b1 SELECT g,g%7,g FROM generate_series(1,50) g");
    execute(s, "ANALYZE a1; ANALYZE b1");
    let query = "SELECT a.id, (SELECT max(b.v) FROM b1 b WHERE b.k = a.k) FROM a1 a";
    let got = plan(s, &format!("EXPLAIN {query}"));
    assert!(got.starts_with("Seq Scan on a1 a  (cost=0.00..84.12 rows=50 width=8)"), "{got}");
    let got = plan(s, &format!("EXPLAIN {query} ORDER BY id LIMIT 3"));
    assert!(got.starts_with("Limit  (cost=0.14..5.86 rows=3 width=8)"), "{got}");
}

#[test]
fn a_limit_over_inheritance_breaks_ties_by_every_key() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE t1 (id int, k int, v int); CREATE TABLE t2 () INHERITS (t1); CREATE INDEX ON t1 (v, k)");
    execute(s, "INSERT INTO t2 VALUES (2011, 1, 2), (2006, 4, 2)");
    assert_eq!(seen(s, "SELECT id, k, v FROM t1 ORDER BY v, id LIMIT 1"), "2006|4|2");
}

#[test]
fn an_antijoin_made_of_a_left_join_gives_nulls_for_the_missing_side() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE u (k int, id int); INSERT INTO u VALUES (1,1),(NULL,2),(3,3); ANALYZE u");
    let from = "FROM u a LEFT JOIN u b ON a.k = b.k WHERE b.k IS NULL";
    assert_eq!(seen(s, &format!("SELECT a.k, b.k, b.id, b {from}")), "NULL|NULL|NULL|NULL");
    assert_eq!(seen(s, &format!("SELECT a.k, b.k, coalesce(b.id, 7) {from}")), "NULL|NULL|7");
    assert_eq!(seen(s, &format!("SELECT count(b.k), count(*) {from}")), "0|1");
}

#[test]
fn a_parameterised_brin_bitmap_scan_counts_its_pages() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE t (d date); INSERT INTO t VALUES ('2020-01-05'), ('2019-12-31'); CREATE INDEX ON t USING brin (d)");
    execute(s, "SET enable_seqscan = off");
    assert_eq!(seen(s, "SELECT count(*) FROM t a JOIN t b ON a.d = b.d"), "2");
    let got = plan(s, "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) SELECT count(*) FROM t a JOIN t b ON a.d = b.d");
    assert!(got.contains("Bitmap Index Scan on t_d_idx (actual rows=10.00 loops=2)"), "{got}");
}

#[test]
fn a_window_key_has_the_parentheses_of_the_node_that_computes_it() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE g (p point, a int); INSERT INTO g SELECT point(i,i), i%5 FROM generate_series(1,100) i");
    execute(s, "CREATE INDEX ON g USING gist (p); CREATE INDEX ON g ((a+1)); ANALYZE g; SET enable_seqscan = off");
    let got = plan(s, "EXPLAIN (COSTS OFF) SELECT rank() OVER (ORDER BY p <-> point '(0,0)') FROM g");
    assert!(got.contains("Window: w1 AS (ORDER BY (p <-> '(0,0)'::point) ROWS UNBOUNDED PRECEDING)"), "{got}");
    let got = plan(s, "EXPLAIN (COSTS OFF) SELECT rank() OVER (ORDER BY a+1) FROM g");
    assert!(got.contains("Window: w1 AS (ORDER BY (a + 1) ROWS UNBOUNDED PRECEDING)"), "{got}");
    let got = plan(s, "EXPLAIN (COSTS OFF) SELECT rank() OVER (PARTITION BY a+1 ORDER BY -a) FROM g");
    assert!(got.contains("Window: w1 AS (PARTITION BY ((a + 1)) ORDER BY ((- a)) ROWS UNBOUNDED PRECEDING)"), "{got}");
}

#[test]
fn a_parallel_worker_takes_advisory_locks_and_gives_them_up_when_it_ends() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    for (name, lock) in [("lk", "pg_advisory_xact_lock"), ("lks", "pg_advisory_lock")] {
        execute(s, &format!("CREATE FUNCTION {name}(int) RETURNS int LANGUAGE plpgsql PARALLEL SAFE AS 'begin perform {lock}($1); return $1; end'"));
    }
    execute(s, "CREATE TABLE n (i int); INSERT INTO n SELECT generate_series(1,5)");
    let held = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'";
    execute(s, "BEGIN; SELECT pg_advisory_xact_lock(1); SET debug_parallel_query = on");
    assert_eq!(seen(s, "SELECT sum(lk(i)) FROM n"), "15");
    assert_eq!(seen(s, "SELECT sum(lks(i + 100)) FROM n"), "515");
    execute(s, "SET debug_parallel_query = off");
    // Only the leader's own lock is left.
    assert_eq!(seen(s, held), "1");
    execute(s, "COMMIT");
    assert_eq!(seen(s, held), "0");
}

#[test]
fn a_condition_with_a_sub_select_on_a_lateral_column_is_kept_under_a_left_join() {
    let db = Database::in_memory().unwrap();
    let s = &mut session(&db, "main");
    execute(s, "CREATE TABLE c (oid int, kind text); INSERT INTO c VALUES (1,'r'); CREATE TABLE att (rel int); INSERT INTO att VALUES (1)");
    execute(s, "CREATE TABLE st (rel int, inh bool); INSERT INTO st VALUES (1,false); CREATE TABLE lo (oid int); INSERT INTO lo VALUES (1)");
    let from = "SELECT c.oid FROM c CROSS JOIN LATERAL (SELECT c.kind IN ('p','I')) p(inherited) LEFT JOIN lo ON lo.oid = c.oid";
    let missing = "EXISTS (SELECT 1 FROM att a WHERE a.rel = c.oid AND NOT EXISTS \
                   (SELECT 1 FROM st s WHERE s.rel = a.rel AND s.inh = p.inherited))";
    assert_eq!(seen(s, &format!("{from} WHERE {missing} OR false")), "");
    assert_eq!(seen(s, &format!("{from} WHERE (SELECT p.inherited) OR c.oid = 99")), "");
    assert_eq!(seen(s, &format!("{from} WHERE (SELECT NOT p.inherited) OR c.oid = 99")), "1");
}
