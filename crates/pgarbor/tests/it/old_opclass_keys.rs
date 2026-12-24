//! Indexes of an older PGArbor that keyed a `bpchar_ops` index on a text column as text (amendment
//! `catalog-opclass-key-encoding`). Expected rows are PostgreSQL 18.7's.
//!
//! `fixtures/old_bpchar_index_keys.pga` was written by the older build:
//! t(id, f text) with index t_bp (f bpchar_ops) over 'foo', 'foo  ', 'bar', 'baz'; v(f d), d a domain over
//! text, with v_bp (f bpchar_ops) over 'a '; u(f text) with unique u_bp (f bpchar_ops) over 'z' and 'z  ',
//! which that build let in; p partitioned by list (k) with unique p_bp (k, f bpchar_ops) over (1, 'q ').
use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

const OLD: &[u8] = include_bytes!("fixtures/old_bpchar_index_keys.pga");

fn count(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    execute(s, "SET enable_seqscan = off");
    execute(s, "SET enable_bitmapscan = off");
    rows(s, sql)
}

#[test]
fn an_old_index_is_not_read_in_a_file_opened_for_reading() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    std::fs::write(&path, OLD).unwrap();
    let db = Database::open(&path, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    let mut s = session(&db, "main");
    assert_eq!(count(&mut s, "SELECT count(*) FROM t WHERE f::bpchar = 'foo'"), [[Datum::Int8(2)]]);
    assert_eq!(count(&mut s, "SELECT count(*) FROM v WHERE f::bpchar = 'a'"), [[Datum::Int8(1)]]);
}

#[test]
fn an_old_index_is_rebuilt_when_the_file_is_first_opened_for_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    std::fs::write(&path, OLD).unwrap();
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    let plan = count(&mut s, "EXPLAIN (COSTS OFF) SELECT id FROM t WHERE f::bpchar = 'foo'");
    assert!(format!("{plan:?}").contains("t_bp"), "{plan:?}");
    assert_eq!(count(&mut s, "SELECT count(*) FROM t WHERE f::bpchar = 'foo'"), [[Datum::Int8(2)]]);
    execute(&mut s, "DELETE FROM t WHERE f::bpchar = 'foo'");
    assert_eq!(count(&mut s, "SELECT count(*) FROM t"), [[Datum::Int8(2)]]);
    assert_eq!(count(&mut s, "SELECT count(*) FROM v WHERE f::bpchar = 'a'"), [[Datum::Int8(1)]]);
    let error = s.simple_query("INSERT INTO p VALUES (1, 'q')").expect_err("duplicate");
    assert_eq!(error.sqlstate.code(), "23505");

    // The unique index over two equal values cannot be rebuilt: it stays unread and refuses writes.
    assert_eq!(count(&mut s, "SELECT count(*) FROM u WHERE f::bpchar = 'z'"), [[Datum::Int8(2)]]);
    for sql in ["INSERT INTO u VALUES ('z')", "INSERT INTO u VALUES ('z') ON CONFLICT DO NOTHING"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "55000", "{sql}");
        assert_eq!(error.message, "index \"u_bp\" holds bpchar or text keys of an older PGArbor and has to be rebuilt");
    }
    assert_eq!(s.simple_query("REINDEX INDEX u_bp").expect_err("duplicates").sqlstate.code(), "23505");
    execute(&mut s, "DROP INDEX u_bp");
    execute(&mut s, "DELETE FROM u WHERE f = 'z  '");
    execute(&mut s, "CREATE UNIQUE INDEX u_bp ON u (f bpchar_ops)");
    assert_eq!(s.simple_query("INSERT INTO u VALUES ('z ')").expect_err("duplicate").sqlstate.code(), "23505");
}
