//! What an index build records about its table, and the settings that decide it. Values recorded from
//! PostgreSQL 18.6 with `autovacuum = on`.
use crate::support::*;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn sizes(s: &mut Session) -> String {
    let sql = "SELECT relname || ' ' || relpages || ' ' || reltuples FROM pg_class \
               WHERE relnamespace = 'public'::regnamespace ORDER BY relname";
    let lines = rows(s, sql).into_iter().flatten().map(|d| match d {
        Datum::Text(t) => t.to_string(),
        other => panic!("text expected: {other:?}"),
    });
    lines.collect::<Vec<_>>().join(", ")
}

#[test]
fn an_index_build_counts_the_table_while_autovacuum_is_active_for_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b text)");
    execute(&mut s, "CREATE TABLE t_off (a int) WITH (autovacuum_enabled = false)");
    execute(&mut s, "INSERT INTO t SELECT g, 'x' FROM generate_series(1, 1000) g");
    execute(&mut s, "INSERT INTO t_off SELECT generate_series(1, 1000)");
    execute(&mut s, "SET track_counts = off");
    execute(&mut s, "CREATE INDEX t_i ON t (a) WHERE a < 10");
    assert!(sizes(&mut s).starts_with("t 0 -1, "), "{}", sizes(&mut s));
    execute(&mut s, "RESET track_counts");
    execute(&mut s, "REINDEX INDEX t_i");
    execute(&mut s, "CREATE INDEX t_off_i ON t_off (a)");
    assert_eq!(sizes(&mut s), "t 5 1000, t_i 2 9, t_off 0 -1, t_off_i 5 1000");
}

#[test]
fn alter_system_takes_effect_at_the_reload() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let show = |s: &mut Session| rows(s, "SELECT setting || ' ' || source FROM pg_settings WHERE name = 'autovacuum'");
    let text = |v: &str| vec![vec![Datum::Text(v.into())]];
    execute(&mut s, "ALTER SYSTEM SET autovacuum = off");
    assert_eq!(show(&mut s), text("on default"));
    execute(&mut s, "SELECT pg_reload_conf()");
    assert_eq!(show(&mut s), text("off configuration file"));
    execute(&mut s, "ALTER SYSTEM RESET autovacuum");
    execute(&mut s, "SELECT pg_reload_conf()");
    assert_eq!(show(&mut s), text("on default"));
}
