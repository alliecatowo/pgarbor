//! The rows of a TOAST table and how columns are stored. Values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The rows of a query of one text column.
fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let cell = |d: &Datum| match d {
        Datum::Text(t) => t.to_string(),
        Datum::Null => "null".to_string(),
        other => panic!("{sql}: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join("|")).collect()
}

fn toast(s: &mut Session, table: &str) -> String {
    text(s, &format!("SELECT reltoastrelid::regclass::text FROM pg_class WHERE oid = '{table}'::regclass")).remove(0)
}

const HASHES: &str = "(SELECT string_agg(md5(g::text), '' ORDER BY g) FROM generate_series(1, 200) g)";

/// `st`: compressed with each method, uncompressed, short and NULL values of several types.
fn stored(s: &mut Session) {
    execute(
        s,
        "CREATE TABLE st (id int PRIMARY KEY, p text, l text COMPRESSION lz4, e text STORAGE EXTERNAL, m text STORAGE MAIN, \
         j jsonb, n numeric, a int[])",
    );
    execute(
        s,
        "INSERT INTO st VALUES (1, repeat('abcdefghij', 30000), repeat('hello world ', 40000), repeat('0123456789', 500), \
         repeat('main', 1000), null, null, null), (2, 'short', 'short', 'short', 'short', '{\"a\": 1}', 1.5, '{1,2,3}')",
    );
    execute(
        s,
        &format!(
            "INSERT INTO st VALUES (3, {HASHES}, {HASHES}, null, \
             (SELECT string_agg(md5(g::text), '' ORDER BY g) FROM generate_series(1, 100) g), \
             (SELECT jsonb_agg(md5(g::text) ORDER BY g) FROM generate_series(1, 200) g), null, \
             (SELECT array_agg(g * 7919 ORDER BY g) FROM generate_series(1, 3000) g))"
        ),
    );
}

#[test]
fn chunks_hold_the_bytes_postgresql_stores() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    stored(&mut s);
    let toast = toast(&mut s, "st");
    let values = format!(
        "SELECT count(*) || ' ' || sum(length(chunk_data)) || ' ' || md5(string_agg(chunk_data, '' ORDER BY chunk_seq)) \
         FROM {toast} GROUP BY chunk_id"
    );
    let mut got = text(&mut s, &values);
    got.sort();
    assert_eq!(
        got,
        [
            "1 1908 9c1ff8096e45aba29f738d3319f88256",
            "2 3450 c6e9ce1d8535b02f5e9c85d4976c6b2c",
            "3 5000 7408ca0788d91a8434b95ec0186f1b21",
            "4 6400 7489150b15eff6c6397a46bf0d018c05",
            "4 6400 7489150b15eff6c6397a46bf0d018c05",
            "4 7204 009c57d3274c35c82cb994b99b3df5aa",
            "7 12020 41e38db55e81d5db6938dbe5c16f0b8b",
        ]
    );
    let places = format!("SELECT string_agg(ctid || ' ' || chunk_seq || ' ' || length(chunk_data), ', ' ORDER BY ctid) FROM {toast}");
    assert_eq!(
        text(&mut s, &places),
        ["(0,1) 0 1996, (0,2) 1 1454, (0,3) 0 1996, (0,4) 1 1996, (0,5) 6 44, (1,1) 2 1008, (1,2) 0 1908, (1,3) 0 1996, \
          (1,4) 1 1996, (2,1) 2 1996, (2,2) 3 1996, (2,3) 4 1996, (2,4) 5 1996, (3,1) 0 1996, (3,2) 1 1996, (3,3) 2 1996, \
          (3,4) 3 1216, (4,1) 0 1996, (4,2) 1 1996, (4,3) 2 1996, (4,4) 3 412, (5,1) 0 1996, (5,2) 1 1996, (5,3) 2 1996, \
          (5,4) 3 412"]
    );
    let e = s.simple_query(&format!("SELECT * FROM {toast} FOR UPDATE")).expect_err("not lockable");
    assert_eq!(e.sqlstate.0, *b"42809");
}

#[test]
fn functions_tell_how_a_column_is_stored() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    stored(&mut s);
    let methods = "SELECT concat_ws(' ', id, coalesce(pg_column_compression(p), '-'), coalesce(pg_column_compression(l), '-'), \
         coalesce(pg_column_compression(e), '-'), coalesce(pg_column_compression(m), '-')) FROM st ORDER BY id";
    assert_eq!(text(&mut s, methods), ["1 pglz lz4 - pglz", "2 - - - -", "3 - - - -"]);
    let sizes = "SELECT concat_ws(' ', pg_column_size(p), pg_column_size(l), pg_column_size(e), pg_column_size(m), \
         pg_column_size(j), pg_column_size(n), pg_column_size(a)) FROM st ORDER BY id";
    assert_eq!(text(&mut s, sizes), ["3450 1908 5000 60", "6 6 6 6 25 7 33", "6400 6400 3204 7204 12020"]);
    let ids = "SELECT concat_ws(' ', pg_column_toast_chunk_id(p) IS NULL, pg_column_toast_chunk_id(e) IS NULL, \
         pg_column_toast_chunk_id(m) IS NULL, pg_column_toast_chunk_id(a) IS NULL) FROM st ORDER BY id";
    assert_eq!(text(&mut s, ids), ["f f t t", "t t t t", "f t t f"]);
    let toast = toast(&mut s, "st");
    let found = format!("SELECT count(*)::text FROM {toast} c JOIN st ON c.chunk_id = pg_column_toast_chunk_id(st.p)");
    assert_eq!(text(&mut s, &found), ["6"]);

    // In conditions, aggregates and groups, and on the missing side of an outer join.
    assert_eq!(text(&mut s, "SELECT id::text FROM st WHERE pg_column_compression(l) = 'lz4'"), ["1"]);
    assert_eq!(text(&mut s, "SELECT max(pg_column_size(p))::text FROM st GROUP BY id % 2 ORDER BY id % 2"), ["6", "6400"]);
    let dependent = "SELECT id || coalesce(pg_column_compression(p), '-') FROM st GROUP BY id ORDER BY id";
    assert_eq!(text(&mut s, dependent), ["1pglz", "2-", "3-"]);
    let outer = "SELECT a.id || coalesce(pg_column_compression(b.p), '-') FROM st a LEFT JOIN st b ON b.id = a.id - 1 ORDER BY a.id";
    assert_eq!(text(&mut s, outer), ["1-", "2pglz", "3-"]);
    // A computed value is not stored.
    assert_eq!(text(&mut s, "SELECT pg_column_compression(p || '') FROM st WHERE id = 1"), ["null"]);
    let e = s.simple_query("SELECT pg_column_compression(p) FROM (SELECT p FROM st OFFSET 0) q").expect_err("not followed");
    assert_eq!(e.sqlstate.0, *b"0A000");
}

#[test]
fn an_unchanged_value_keeps_its_chunks() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    stored(&mut s);
    let id = "SELECT pg_column_toast_chunk_id(p)::text FROM st WHERE e IS NOT NULL AND length(e) > 5";
    let first = text(&mut s, id);
    execute(&mut s, "UPDATE st SET id = 11 WHERE id = 1");
    assert_eq!(text(&mut s, id), first);
    execute(&mut s, "ALTER TABLE st ALTER p SET COMPRESSION lz4, ALTER e SET STORAGE EXTENDED");
    let size = "SELECT pg_column_size(e)::text FROM st WHERE id = 11";
    assert_eq!(text(&mut s, size), ["5000"], "the setting counts for new values");
    execute(&mut s, "VACUUM FULL st");
    assert_eq!(text(&mut s, id), first);
    assert_eq!(text(&mut s, size), ["79"], "the new TOAST table is written by the present settings");
    let method = "SELECT pg_column_compression(p) FROM st WHERE id = 11";
    assert_eq!(text(&mut s, method), ["pglz"], "the setting counts for new values");
    execute(&mut s, "UPDATE st SET p = p || 'x' WHERE id = 11");
    assert_ne!(text(&mut s, id), first);
    assert_eq!(text(&mut s, method), ["lz4"]);
    execute(&mut s, "SET default_toast_compression = lz4");
    execute(&mut s, "CREATE TABLE d (t text)");
    execute(&mut s, "INSERT INTO d VALUES (repeat('abcdefghij', 30000))");
    assert_eq!(text(&mut s, "SELECT pg_column_compression(t) FROM d"), ["lz4"]);
}

/// A page has room for as many chunks as fit, not for four.
#[test]
fn short_chunks_share_pages() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE big (id int, a text STORAGE EXTERNAL)");
    execute(&mut s, "INSERT INTO big SELECT g, repeat('x', 2100) FROM generate_series(1, 100) g");
    let toast = "(SELECT reltoastrelid FROM pg_class WHERE relname = 'big')";
    assert_eq!(text(&mut s, &format!("SELECT pg_relation_size({toast})::text")), ["278528"]);
    execute(&mut s, "DELETE FROM big WHERE id <= 50");
    execute(&mut s, "VACUUM big");
    assert_eq!(text(&mut s, &format!("SELECT relpages || ' ' || reltuples FROM pg_class WHERE oid = {toast}")), ["34 100"]);
}

/// Updating only the smaller of two external values keeps the larger one external, with its chunks, also
/// after a ROLLBACK. PostgreSQL 18.6 keeps `a` external: its pointer is unchanged and its one chunk stays.
#[test]
fn an_unchanged_external_value_stays_external_when_the_row_shrinks() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE ext (id int PRIMARY KEY, a text STORAGE EXTERNAL, b text STORAGE EXTERNAL)");
    execute(&mut s, "INSERT INTO ext VALUES (1, repeat('a', 1500), repeat('b', 1300))");
    let toast = toast(&mut s, "ext");
    let chunks = format!("SELECT count(*)::text FROM {toast}");
    let external = "SELECT (pg_column_toast_chunk_id(a) IS NOT NULL)::text FROM ext";
    assert_eq!(text(&mut s, external), ["true"]);
    assert_eq!(text(&mut s, &chunks), ["1"]);
    execute(&mut s, "UPDATE ext SET b = 'short' WHERE id = 1");
    assert_eq!(text(&mut s, "SELECT length(a) || ' ' || length(b) FROM ext"), ["1500 5"]);
    assert_eq!(text(&mut s, "SELECT pg_column_size(a)::text FROM ext"), ["1500"]);
    assert_eq!(text(&mut s, external), ["true"]);
    assert_eq!(text(&mut s, &chunks), ["1"], "the chunks of the unchanged value are still in the TOAST table");
    execute(&mut s, "BEGIN");
    execute(&mut s, "UPDATE ext SET b = 'tiny' WHERE id = 1");
    execute(&mut s, "ROLLBACK");
    assert_eq!(text(&mut s, "SELECT length(a) || ' ' || length(b) FROM ext"), ["1500 5"]);
    assert_eq!(text(&mut s, external), ["true"]);
    assert_eq!(text(&mut s, &chunks), ["1"]);
    // A rewrite stores the row that now fits inline: PostgreSQL 18.6 reports 1504 and no chunk id.
    execute(&mut s, "VACUUM FULL ext");
    assert_eq!(text(&mut s, external), ["false"]);
    assert_eq!(text(&mut s, "SELECT pg_column_size(a)::text FROM ext"), ["1504"]);
}
