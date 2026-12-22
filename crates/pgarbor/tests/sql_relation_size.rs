//! Relation sizes count the pages PostgreSQL would need for the visible rows. Values checked against
//! PostgreSQL 18.6 where it has no free-space map yet.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn row(s: &mut Session, sql: &str) -> Vec<Datum> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows[0].clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

fn sizes(s: &mut Session, sql: &str) -> Vec<i64> {
    let int8 = |d: &Datum| match d {
        Datum::Int8(v) => *v,
        other => panic!("expected int8: {other:?}"),
    };
    row(s, sql).iter().map(int8).collect()
}

#[test]
fn sizes_follow_the_heap_and_btree_page_layout() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE tt(a int, b text); CREATE TABLE tu(a varchar(10)); CREATE SEQUENCE sq;
         CREATE TABLE t(a int, b int); INSERT INTO t SELECT g, g FROM generate_series(1, 1000) g;
         CREATE INDEX t_a ON t(a); CREATE INDEX t_none ON t(b) WHERE b < 0;
         CREATE VIEW v AS SELECT 1; CREATE TABLE p(a int) PARTITION BY RANGE (a)",
    )
    .expect("setup");
    // An unbounded text column brings an empty TOAST table, whose index has its metapage.
    assert_eq!(sizes(&mut s, "SELECT pg_relation_size('tt'), pg_table_size('tt'), pg_table_size('tu')"), [0, 8192, 0]);
    assert_eq!(sizes(&mut s, "SELECT pg_relation_size('v'), pg_relation_size('p'), pg_relation_size('sq')"), [0, 0, 8192]);
    // 226 rows of two integers fit on a page; 1000 keys take three leaves, the root and the metapage.
    assert_eq!(
        sizes(&mut s, "SELECT pg_relation_size('t'), pg_relation_size('t_a'), pg_relation_size('t_none')"),
        [5 * 8192, 5 * 8192, 8192]
    );
    assert_eq!(sizes(&mut s, "SELECT pg_indexes_size('t'), pg_total_relation_size('t')"), [6 * 8192, 11 * 8192]);
    let all = sizes(&mut s, "SELECT pg_database_size(current_database()), pg_relation_size('pg_proc')");
    assert!(all[0] > all[1] && all[1] > 0, "{all:?}");
}

#[test]
fn reload_moves_the_configuration_load_time_and_needs_a_superuser() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(row(&mut s, "SELECT pg_reload_conf()"), [Datum::Bool(true)]);
    assert_eq!(row(&mut s, "SELECT pg_conf_load_time() >= pg_postmaster_start_time()"), [Datum::Bool(true)]);
    s.simple_query("CREATE ROLE plain; SET ROLE plain").expect("role");
    let refused = s.simple_query("SELECT pg_reload_conf()").expect_err("not a superuser");
    assert_eq!((refused.sqlstate.code(), refused.message.as_str()), ("42501", "permission denied for function pg_reload_conf"));
}

#[test]
fn an_unlogged_relation_has_init_forks() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE UNLOGGED TABLE u(a int PRIMARY KEY, b text, c int[], p point); CREATE INDEX uh ON u USING hash(a);
         CREATE INDEX ugin ON u USING gin(c); CREATE INDEX ugist ON u USING gist(p); CREATE INDEX uspg ON u USING spgist(p);
         CREATE INDEX ubrin ON u USING brin(a); CREATE UNLOGGED TABLE e(a int); CREATE UNLOGGED SEQUENCE sq;
         CREATE TABLE l(a int PRIMARY KEY)",
    )
    .expect("setup");
    let init = |names: &str| format!("SELECT {}", names.split(' ').map(|n| format!("pg_relation_size('{n}', 'init')")).collect::<Vec<_>>().join(", "));
    assert_eq!(
        sizes(&mut s, &init("u u_pkey uh ugin ugist uspg ubrin e sq l l_pkey")),
        [0, 1, 4, 2, 1, 3, 1, 0, 1, 0, 0].map(|pages| pages * 8192)
    );
    // The other sizes add all forks up: the TOAST index of `u` has two of one page each.
    assert_eq!(
        sizes(&mut s, "SELECT pg_table_size('u'), pg_table_size('e'), pg_total_relation_size('u_pkey'), pg_total_relation_size('sq'), pg_relation_size('u_pkey')"),
        [2 * 8192, 0, 2 * 8192, 2 * 8192, 8192]
    );
    let difference = sizes(&mut s, "SELECT pg_indexes_size('u') - (SELECT sum(pg_relation_size(i::regclass)) FROM unnest('{u_pkey,uh,ugin,ugist,uspg,ubrin}'::text[]) i)::bigint");
    assert_eq!(difference, [12 * 8192]);
}

#[test]
fn measuring_an_index_reads_its_entries_and_runs_none_of_its_functions() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE FUNCTION f(text) RETURNS text IMMUTABLE LANGUAGE plpgsql AS 'BEGIN RETURN $1; END';
         CREATE TABLE t(a int, b text, c int[]);
         INSERT INTO t SELECT g, repeat('x', g % 50), ARRAY[g] FROM generate_series(1, 2000) g;
         INSERT INTO t VALUES (NULL, NULL, NULL);
         CREATE INDEX plain ON t(a, b); CREATE INDEX expr ON t(a, f(b));
         CREATE INDEX descending ON t(f(b) DESC, a) INCLUDE (b);
         CREATE INDEX plain_included ON t(b DESC, a) INCLUDE (b);
         CREATE INDEX partial ON t(a) WHERE f(b) > 'xx'; CREATE INDEX half ON t(a) WHERE length(b) > 2;
         CREATE INDEX hashed ON t USING hash(f(b)); CREATE INDEX gin ON t USING gin((c || a));
         CREATE INDEX brin ON t USING brin(f(b))",
    )
    .expect("setup");
    let all = "SELECT pg_relation_size('plain'), pg_relation_size('expr'), pg_relation_size('plain_included'),
               pg_relation_size('descending'), pg_relation_size('partial'), pg_relation_size('half'),
               pg_relation_size('hashed'), pg_relation_size('gin'), pg_relation_size('brin'), pg_indexes_size('t')";
    let before = sizes(&mut s, all);
    assert_eq!(before[0], before[1]);
    assert_eq!(before[2], before[3]);
    assert_eq!(before[4], before[5]);
    s.simple_query("CREATE OR REPLACE FUNCTION f(text) RETURNS text IMMUTABLE LANGUAGE plpgsql AS 'BEGIN RAISE ''changed''; END'")
        .expect("replace");
    assert_eq!(sizes(&mut s, all), before);
}

#[test]
fn database_size_needs_connect_or_read_all_stats() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE ROLE plain; REVOKE CONNECT ON DATABASE postgres FROM public; SET ROLE plain").expect("role");
    let size = "SELECT pg_database_size('postgres')";
    for sql in [size, "SELECT pg_database_size(oid) FROM pg_database WHERE datname = 'postgres'"] {
        let refused = s.simple_query(sql).expect_err(sql);
        assert_eq!((refused.sqlstate.code(), refused.message.as_str()), ("42501", "permission denied for database postgres"));
    }
    for (grant, revoke) in [
        ("GRANT pg_read_all_stats TO plain", "REVOKE pg_read_all_stats FROM plain"),
        ("GRANT CONNECT ON DATABASE postgres TO plain", "REVOKE CONNECT ON DATABASE postgres FROM plain"),
    ] {
        s.simple_query(&format!("RESET ROLE; {grant}; SET ROLE plain")).expect(grant);
        assert!(sizes(&mut s, size)[0] > 0, "{grant}");
        s.simple_query(&format!("RESET ROLE; {revoke}; SET ROLE plain")).expect(revoke);
        s.simple_query(size).expect_err(revoke);
    }
}
