//! The index searches of foreign key checks and of ON CONFLICT count as scans, as in PostgreSQL.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn foreign_key_checks_and_arbiters_are_counted() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE pa(id int PRIMARY KEY)");
    execute(s, "CREATE TABLE ch(p int REFERENCES pa)");
    execute(s, "INSERT INTO pa SELECT generate_series(1, 5)");
    execute(s, "INSERT INTO ch SELECT 1 FROM generate_series(1, 10)");
    execute(s, "SELECT pg_stat_force_next_flush()");
    let index = "SELECT idx_scan, idx_tup_read, idx_tup_fetch FROM pg_stat_user_indexes WHERE indexrelname = 'pa_pkey'";
    assert_eq!(seen(s, index), "10|10|10");
    execute(s, "CREATE TABLE oc(a int PRIMARY KEY)");
    execute(s, "INSERT INTO oc VALUES (1), (2) ON CONFLICT DO NOTHING");
    execute(s, "INSERT INTO oc VALUES (1), (3) ON CONFLICT DO NOTHING");
    execute(s, "SELECT pg_stat_force_next_flush()");
    let index = "SELECT idx_scan, idx_tup_read, idx_tup_fetch FROM pg_stat_user_indexes WHERE indexrelname = 'oc_pkey'";
    assert_eq!(seen(s, index), "4|1|1");
    execute(s, "INSERT INTO oc VALUES (1) ON CONFLICT (a) DO UPDATE SET a = oc.a");
    execute(s, "SELECT pg_stat_force_next_flush()");
    assert_eq!(seen(s, index), "5|2|2");
    // The check of the referencing table reads it until a row refers to the key.
    execute(s, "CREATE TABLE p2(id int PRIMARY KEY)");
    execute(s, "CREATE TABLE c2(p int REFERENCES p2)");
    execute(s, "INSERT INTO p2 VALUES (1), (2)");
    execute(s, "INSERT INTO c2 VALUES (1), (1)");
    execute(s, "DELETE FROM p2 WHERE id = 2");
    execute(s, "SELECT pg_stat_force_next_flush()");
    assert_eq!(seen(s, "SELECT seq_scan, seq_tup_read FROM pg_stat_user_tables WHERE relname = 'c2'"), "1|2");
}
