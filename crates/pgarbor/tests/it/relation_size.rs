//! Relation sizes follow PostgreSQL's page layout. Expected numbers are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// `(pg_relation_size, pg_table_size, pg_indexes_size, pg_total_relation_size)`.
fn sizes(s: &mut Session, rel: &str) -> Vec<i64> {
    let out = rows(
        s,
        &format!(
            "SELECT pg_relation_size('{rel}'), pg_table_size('{rel}'), pg_indexes_size('{rel}'), \
             pg_total_relation_size('{rel}')"
        ),
    );
    let row = out.first().expect("one row");
    row.iter().map(|d| if let Datum::Int8(n) = d { *n } else { panic!("not a size: {d:?}") }).collect()
}

#[test]
fn an_empty_index_has_the_pages_of_its_access_method() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE am (id int4, a int4[], p point, b int4range)");
    for (name, on, want) in [
        ("am_btree", "btree (id)", 8192),
        ("am_hash", "hash (id)", 32768),
        ("am_gist", "gist (b)", 8192),
        ("am_gin", "gin (a)", 16384),
        ("am_spgist", "spgist (p)", 24576),
    ] {
        execute(&mut s, &format!("CREATE INDEX {name} ON am USING {on}"));
        assert_eq!(sizes(&mut s, name), [want, want, 0, want], "{name}");
    }
    assert_eq!(sizes(&mut s, "am"), [0, 8192, 90112, 98304]);
    // A BRIN index also has a free space map, so only its main fork is compared.
    execute(&mut s, "CREATE INDEX am_brin ON am USING brin (id)");
    assert_eq!(sizes(&mut s, "am_brin")[0], 24576);
}

#[test]
fn empty_relations() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (columns, want) in [
        ("id int4, body text", [0, 8192, 0, 8192]),
        ("id int4", [0, 0, 0, 0]),
        ("a varchar(10)", [0, 0, 0, 0]),
        ("a varchar(3000)", [0, 8192, 0, 8192]),
        ("j jsonb, a int4[]", [0, 8192, 0, 8192]),
        ("b bit(5), c char(5), n name", [0, 0, 0, 0]),
        ("id int4 PRIMARY KEY, t text", [0, 8192, 8192, 16384]),
    ] {
        execute(&mut s, &format!("CREATE TABLE sized ({columns})"));
        assert_eq!(sizes(&mut s, "sized"), want, "{columns}");
        execute(&mut s, "DROP TABLE sized");
    }
    execute(&mut s, "CREATE SEQUENCE sq");
    assert_eq!(sizes(&mut s, "sq"), [8192, 8192, 0, 8192]);
    execute(&mut s, "CREATE VIEW v AS SELECT 1");
    assert_eq!(sizes(&mut s, "v"), [0, 0, 0, 0]);
}

#[test]
fn rows_fill_pages() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text)");
    execute(&mut s, "INSERT INTO sized SELECT g, repeat('x', 100) FROM generate_series(1, 1000) g");
    let got = sizes(&mut s, "sized");
    assert_eq!(got[0], 147456);
    assert_eq!(got[2], 40960);
    assert_eq!(got[3], got[1] + got[2]);
}

#[test]
fn column_storage_decides_what_is_compressed_or_moved_out() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    // PostgreSQL's heap sizes; its table sizes add the free space and visibility maps, not counted here.
    for (storage, heap, table) in [("plain", 81920, 81920), ("main", 8192, 16384), ("external", 8192, 106_496)] {
        execute(&mut s, &format!("CREATE TABLE {storage}_t(a text)"));
        execute(&mut s, &format!("ALTER TABLE {storage}_t ALTER a SET STORAGE {storage}"));
        execute(&mut s, &format!("INSERT INTO {storage}_t SELECT repeat('x', 3000) FROM generate_series(1, 20)"));
        let got = sizes(&mut s, &format!("{storage}_t"));
        assert_eq!(got[..2], [heap, table], "{storage}");
    }
}

#[test]
fn sizes_without_indexes_do_not_evaluate_index_expressions() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let function = "CREATE OR REPLACE FUNCTION ix(int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS";
    execute(&mut s, &format!("{function} $$ BEGIN RETURN $1; END $$"));
    execute(&mut s, "CREATE TABLE h(a int); CREATE INDEX h_ix ON h(ix(a)); CREATE INDEX h_a ON h(a)");
    execute(&mut s, "INSERT INTO h VALUES (1)");
    execute(&mut s, &format!("{function} $$ BEGIN RAISE 'boom'; END $$"));
    let got = rows(&mut s, "SELECT pg_relation_size('h'), pg_table_size('h'), pg_relation_size('h_a')");
    assert_eq!(got, vec![vec![Datum::Int8(8192), Datum::Int8(8192), Datum::Int8(16384)]]);
}

#[test]
fn a_table_without_indexes_has_no_index_size() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE plain(a text); CREATE TABLE empty()");
    execute(&mut s, "INSERT INTO plain SELECT repeat('x', 1000) FROM generate_series(1, 20)");
    let got = rows(&mut s, "SELECT pg_indexes_size('plain'), pg_indexes_size('empty')");
    assert_eq!(got, vec![vec![Datum::Int8(0), Datum::Int8(0)]]);
    execute(&mut s, "CREATE INDEX ON plain(a)");
    let got = rows(&mut s, "SELECT pg_indexes_size('plain') > 0");
    assert_eq!(got, vec![vec![Datum::Bool(true)]]);
}
