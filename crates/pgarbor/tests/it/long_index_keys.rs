//! B-tree entries with long values. Expectations from PostgreSQL 18.6.
use pgarbor::{Database, Datum, Session, SessionOptions, StatementResult};

fn text(s: &mut Session, sql: &str) -> String {
    match &s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")).last().expect("result").result {
        StatementResult::Rows { rows, .. } => match &rows[0][0] { Datum::Text(v) => v.clone(), other => panic!("{sql}: {other:?}") },
        other => panic!("{sql}: {other:?}"),
    }
}

/// `n` characters that do not compress.
const NOISE: &str = "(SELECT left(string_agg(md5(g::text), ''), n) FROM generate_series(1, 300) g, (VALUES (%)) v(n) GROUP BY n)";

fn noise(n: usize) -> String {
    NOISE.replace('%', &n.to_string())
}

#[test]
fn an_entry_is_measured_after_compression() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(a int, b text); CREATE INDEX i ON t(b)").expect("setup");
    for value in ["repeat('abcdefgh', 400)".to_owned(), "repeat('a', 200000)".to_owned(), noise(2240), noise(2560)] {
        s.simple_query(&format!("INSERT INTO t VALUES (1, {value})")).unwrap_or_else(|e| panic!("{value}: {e:?}"));
    }
    let error = s.simple_query(&format!("INSERT INTO t VALUES (2, {})", noise(4160))).expect_err("too long");
    assert_eq!(error.sqlstate.code(), "54000");
    assert_eq!(error.message, "index row size 4176 exceeds btree version 4 maximum 2704 for index \"i\"");
    assert_eq!(error.detail.as_deref(), Some("Index row references tuple (0,5) in relation \"t\"."));
    assert_eq!(
        error.hint.as_deref(),
        Some("Values larger than 1/3 of a buffer page cannot be indexed.\nConsider a function index of an MD5 hash of the value, or use full text indexing.")
    );
    let error = s.simple_query(&format!("INSERT INTO t VALUES (2, {})", noise(9000))).expect_err("far too long");
    assert_eq!(error.message, "index row requires 9016 bytes, maximum size is 8191");
    // A hash index stores only the hash code.
    s.simple_query(&format!("CREATE TABLE h(b text); CREATE INDEX ON h USING hash (b); INSERT INTO h VALUES ({})", noise(9000))).expect("hash");
}

#[test]
fn long_keys_are_found_ordered_and_unique() {
    let dir = tempfile::tempdir().expect("directory");
    let path = dir.path().join("long.pga");
    let check = |s: &mut Session| {
        let query = "SELECT string_agg(a::text, ',') FROM (SELECT a FROM t WHERE b >= repeat('q', 3000) || 'B' ORDER BY b, a) x";
        s.simple_query("SET enable_seqscan = on; SET enable_indexscan = off; SET enable_indexonlyscan = off; SET enable_bitmapscan = off").expect("settings");
        let expected = text(s, query);
        s.simple_query("SET enable_seqscan = off; SET enable_indexscan = on; SET enable_indexonlyscan = on; SET enable_sort = off").expect("settings");
        assert_eq!(text(s, query), expected);
        assert_eq!(text(s, "SELECT string_agg(a::text, ',') FROM t WHERE b = repeat('q', 3003) || 'C'"), "17");
    };
    {
        let db = Database::create(&path, Default::default()).expect("create");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE t(a int, b text PRIMARY KEY); INSERT INTO t SELECT g, repeat('q', 3000 + g % 7) || chr(65 + g % 5) FROM generate_series(1, 35) g").expect("setup");
        check(&mut s);
        let error = s.simple_query("INSERT INTO t VALUES (99, repeat('q', 3003) || 'C')").expect_err("duplicate");
        assert_eq!(error.sqlstate.code(), "23505");
        s.simple_query("DELETE FROM t WHERE a = 5; UPDATE t SET b = b || 'x' WHERE a % 4 = 0; CREATE INDEX ON t(b, a)").expect("changes");
        check(&mut s);
        s.close();
        db.close().expect("close");
    }
    let db = Database::open(&path, Default::default()).expect("open again");
    check(&mut db.session("main", SessionOptions::default()).expect("session"));
}

/// PostgreSQL forms the index tuple over the INCLUDE columns as well, so a small key does not spare an
/// oversized INCLUDE value from the btree limit.
#[test]
fn an_include_column_counts_toward_the_entry_size() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(a int, c text); CREATE INDEX i ON t(a) INCLUDE (c)").expect("setup");
    let error = s.simple_query(&format!("INSERT INTO t VALUES (1, {})", noise(4160))).expect_err("too long");
    assert_eq!(error.sqlstate.code(), "54000");
    assert_eq!(error.message, "index row size 4176 exceeds btree version 4 maximum 2704 for index \"i\"");
    assert_eq!(error.detail.as_deref(), Some("Index row references tuple (0,1) in relation \"t\"."));
}

/// PostgreSQL's grammar puts TABLESPACE after INCLUDE and WITH and before WHERE.
#[test]
fn tablespace_stands_after_include_and_with_in_create_index() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE ti(a int, b int)").expect("setup");
    let error = s.simple_query("CREATE INDEX ON ti (a) TABLESPACE pg_default INCLUDE (b)").expect_err("misplaced include");
    assert_eq!(error.sqlstate.code(), "42601");
    assert_eq!(error.message, "syntax error at or near \"INCLUDE\"");
    let error = s.simple_query("CREATE INDEX ON ti (a) TABLESPACE pg_default WITH (fillfactor = 50)").expect_err("misplaced with");
    assert_eq!(error.message, "syntax error at or near \"WITH\"");
    s.simple_query("CREATE INDEX ON ti (a) INCLUDE (b) WITH (fillfactor = 50) TABLESPACE pg_default WHERE b > 0").expect("grammar order");
    s.simple_query("CREATE INDEX ON ti (a) TABLESPACE pg_default WHERE b > 0").expect("tablespace before where");
}
