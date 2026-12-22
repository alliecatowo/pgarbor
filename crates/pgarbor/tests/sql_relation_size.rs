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
