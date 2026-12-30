//! Relation sizes follow PostgreSQL's page layout. Expected numbers are PostgreSQL 18.6's.

use crate::support;

use pgarbor::Session;
use pgarbor_types::Datum;
use support::{execute, rows};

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
    let (_db, mut s) = crate::support::open_main();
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
    let (_db, mut s) = crate::support::open_main();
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
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text)");
    execute(&mut s, "INSERT INTO sized SELECT g, repeat('x', 100) FROM generate_series(1, 1000) g");
    let got = sizes(&mut s, "sized");
    assert_eq!(got[0], 147456);
    assert_eq!(got[2], 40960);
    assert_eq!(got[3], got[1] + got[2]);
}

const PAGE: i64 = 8192;

fn pages(s: &mut Session) -> (i64, i64) {
    let got = sizes(s, "sized");
    (got[0] / PAGE, got[2] / PAGE)
}

fn fill(s: &mut Session, from: i32, to: i32) {
    execute(s, &format!("INSERT INTO sized SELECT g, repeat('x', 100) FROM generate_series({from}, {to}) g"));
}

fn relpages(s: &mut Session) -> i32 {
    let out = rows(s, "SELECT relpages FROM pg_class WHERE relname = 'sized'");
    match out.first().and_then(|r| r.first()) {
        Some(Datum::Int4(n)) => *n,
        other => panic!("no relpages: {other:?}"),
    }
}

#[test]
fn deleted_rows_keep_their_pages_until_vacuum_truncates() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text)");
    fill(&mut s, 1, 1000);
    execute(&mut s, "DELETE FROM sized WHERE id > 500");
    assert_eq!(pages(&mut s), (18, 5));
    execute(&mut s, "VACUUM sized");
    assert_eq!(pages(&mut s), (9, 5), "the index keeps its pages");
    assert_eq!(relpages(&mut s), 9);
    fill(&mut s, 501, 600);
    assert_eq!(pages(&mut s).0, 11);
}

#[test]
fn vacuum_frees_space_for_later_rows() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text)");
    fill(&mut s, 1, 1000);
    execute(&mut s, "DELETE FROM sized WHERE id <= 500");
    // Twice: the second one finds the last page in use as well.
    for _ in 0..2 {
        execute(&mut s, "VACUUM sized");
        assert_eq!(pages(&mut s).0, 18);
        assert_eq!(relpages(&mut s), 18);
    }
    fill(&mut s, 1, 400);
    assert_eq!(pages(&mut s).0, 18);
    fill(&mut s, 1001, 1300);
    assert_eq!(pages(&mut s).0, 21);
    execute(&mut s, "DELETE FROM sized WHERE id > 1000");
    execute(&mut s, "VACUUM sized");
    assert_eq!(pages(&mut s).0, 18);
    execute(&mut s, "VACUUM FULL sized");
    assert_eq!(pages(&mut s), (16, 5));
}

#[test]
fn updated_rows_leave_dead_versions() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text)");
    fill(&mut s, 1, 1000);
    execute(&mut s, "UPDATE sized SET t = repeat('y', 100)");
    assert_eq!(pages(&mut s), (35, 8));
    execute(&mut s, "VACUUM sized");
    assert_eq!(pages(&mut s), (35, 8));
    execute(&mut s, "UPDATE sized SET t = repeat('z', 100)");
    assert_eq!(pages(&mut s), (35, 8));
    execute(&mut s, "DELETE FROM sized");
    assert_eq!(pages(&mut s), (35, 8));
    execute(&mut s, "VACUUM (INDEX_CLEANUP off) sized");
    assert_eq!(pages(&mut s), (35, 8), "dead line pointers stay on the pages");
    execute(&mut s, "VACUUM sized");
    assert_eq!(pages(&mut s), (0, 8));
    execute(&mut s, "REINDEX TABLE sized");
    assert_eq!(pages(&mut s), (0, 1));
}

#[test]
fn updating_one_row_again_and_again_reuses_its_page() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, n int4)");
    execute(&mut s, "INSERT INTO sized VALUES (1, 0)");
    for _ in 0..500 {
        execute(&mut s, "UPDATE sized SET n = n + 1");
    }
    assert_eq!(pages(&mut s).0, 1);
}

#[test]
fn truncation_follows_option_and_setting() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text) WITH (vacuum_truncate = false)");
    fill(&mut s, 1, 1000);
    execute(&mut s, "DELETE FROM sized WHERE id > 10");
    execute(&mut s, "VACUUM sized");
    assert_eq!(pages(&mut s).0, 18);
    execute(&mut s, "VACUUM (TRUNCATE) sized");
    assert_eq!(pages(&mut s).0, 1);
    execute(&mut s, "ALTER TABLE sized RESET (vacuum_truncate)");
    fill(&mut s, 11, 1000);
    execute(&mut s, "DELETE FROM sized WHERE id > 10");
    execute(&mut s, "SET vacuum_truncate = off");
    execute(&mut s, "VACUUM sized");
    assert_eq!(pages(&mut s).0, 18);
    execute(&mut s, "TRUNCATE sized");
    assert_eq!(pages(&mut s), (0, 1));
}

#[test]
fn a_rolled_back_delete_leaves_nothing_dead() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text)");
    fill(&mut s, 1, 100);
    execute(&mut s, "BEGIN");
    execute(&mut s, "DELETE FROM sized");
    execute(&mut s, "ROLLBACK");
    execute(&mut s, "VACUUM sized");
    assert_eq!(pages(&mut s).0, 2);
}

#[test]
fn toast_pages_follow_vacuum() {
    let (_db, mut s) = crate::support::open_main();
    // A value that compresses would stay in its row.
    execute(&mut s, "CREATE TABLE sized (id int4 PRIMARY KEY, t text STORAGE EXTERNAL)");
    let toast = |s: &mut Session| {
        let got = sizes(s, "sized");
        (got[1] - got[0]) / PAGE
    };
    execute(&mut s, "INSERT INTO sized SELECT g, repeat('x', 5000) FROM generate_series(1, 100) g");
    let full = toast(&mut s);
    execute(&mut s, "DELETE FROM sized WHERE id > 50");
    assert_eq!(toast(&mut s), full);
    execute(&mut s, "VACUUM (PROCESS_TOAST off) sized");
    assert_eq!(toast(&mut s), full);
    execute(&mut s, "VACUUM sized");
    assert!(toast(&mut s) < full);
}

use crate::support::explain_first_col as text;

/// The storage of each column decides which values leave the row. Page counts from PostgreSQL 18.6.
#[test]
fn toast_pages_follow_the_storage_of_each_column() {
    let (_db, mut s) = crate::support::open_main();
    let hashes = |n: u32| format!("(SELECT string_agg(md5(g::text || h), '') FROM generate_series(1, {n}) h)");
    for (columns, values, want) in [
        ("a text", "repeat('x', 5000)".to_string(), [1, 0]),
        ("a text STORAGE EXTERNAL", "repeat('x', 3000)".to_string(), [1, 20]),
        ("a text STORAGE EXTERNAL, b text STORAGE MAIN", format!("repeat('x', 3000), {}", hashes(40)), [7, 20]),
        ("a text STORAGE MAIN", hashes(100), [20, 0]),
    ] {
        execute(&mut s, &format!("CREATE TABLE stored (id int4, {columns})"));
        execute(&mut s, &format!("INSERT INTO stored SELECT g, {values} FROM generate_series(1, 40) g"));
        let sql = "SELECT pg_relation_size(oid) || ' ' || pg_relation_size(reltoastrelid) FROM pg_class WHERE relname = 'stored'";
        assert_eq!(text(&mut s, sql), [format!("{} {}", want[0] * PAGE, want[1] * PAGE)], "{columns}");
        execute(&mut s, "DROP TABLE stored");
    }
}

/// A table has a TOAST table once a column can be stored out of line, and keeps it.
#[test]
fn a_plain_column_needs_no_toast_table() {
    let (_db, mut s) = crate::support::open_main();
    let toast = "SELECT (reltoastrelid <> 0)::text FROM pg_class WHERE relname = 'p'";
    execute(&mut s, "CREATE TABLE p (id int4, t text STORAGE PLAIN)");
    assert_eq!(text(&mut s, toast), ["false"]);
    for storage in ["EXTENDED", "PLAIN"] {
        execute(&mut s, &format!("ALTER TABLE p ALTER t SET STORAGE {storage}"));
        assert_eq!(text(&mut s, toast), ["true"], "after {storage}");
    }
}

#[test]
fn column_storage_decides_what_is_compressed_or_moved_out() {
    let (_db, mut s) = crate::support::open_main();
    // PostgreSQL's heap sizes; its table sizes also hold the free space and visibility maps, not counted here.
    // plain_t keeps the TOAST table (an empty index page) it was created with.
    for (storage, heap, table) in [("plain", 81920, 90112), ("main", 8192, 16384), ("external", 8192, 106_496)] {
        execute(&mut s, &format!("CREATE TABLE {storage}_t(a text)"));
        execute(&mut s, &format!("ALTER TABLE {storage}_t ALTER a SET STORAGE {storage}"));
        execute(&mut s, &format!("INSERT INTO {storage}_t SELECT repeat('x', 3000) FROM generate_series(1, 20)"));
        let got = sizes(&mut s, &format!("{storage}_t"));
        assert_eq!(got[..2], [heap, table], "{storage}");
    }
}

#[test]
fn sizes_without_indexes_do_not_evaluate_index_expressions() {
    let (_db, mut s) = crate::support::open_main();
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
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE plain(a text); CREATE TABLE empty()");
    execute(&mut s, "INSERT INTO plain SELECT repeat('x', 1000) FROM generate_series(1, 20)");
    let got = rows(&mut s, "SELECT pg_indexes_size('plain'), pg_indexes_size('empty')");
    assert_eq!(got, vec![vec![Datum::Int8(0), Datum::Int8(0)]]);
    execute(&mut s, "CREATE INDEX ON plain(a)");
    let got = rows(&mut s, "SELECT pg_indexes_size('plain') > 0");
    assert_eq!(got, vec![vec![Datum::Bool(true)]]);
}

#[test]
fn index_cleanup_off_keeps_the_dead_line_pointers_of_the_toast_table() {
    let (_db, mut s) = crate::support::open_main();
    let fill = "SELECT g, repeat('x', 19960) FROM generate_series(1, 20) g";
    for (table, options, vacuum, want) in [
        ("kept", "", "VACUUM (INDEX_CLEANUP off) kept", 409600),
        ("own", "WITH (toast.vacuum_index_cleanup = off)", "VACUUM own", 409600),
        ("owner", "WITH (vacuum_index_cleanup = off)", "VACUUM owner", 0),
        ("forced", "WITH (toast.vacuum_index_cleanup = off)", "VACUUM (INDEX_CLEANUP on) forced", 0),
    ] {
        execute(&mut s, &format!("CREATE TABLE {table} (id int PRIMARY KEY, v text) {options}"));
        execute(&mut s, &format!("ALTER TABLE {table} ALTER v SET STORAGE EXTERNAL"));
        execute(&mut s, &format!("INSERT INTO {table} {fill}"));
        execute(&mut s, &format!("DELETE FROM {table}"));
        let toast = format!("SELECT pg_relation_size(reltoastrelid) FROM pg_class WHERE relname = '{table}'");
        for _ in 0..2 {
            execute(&mut s, vacuum);
            assert_eq!(rows(&mut s, &toast), [[Datum::Int8(want)]], "{vacuum}");
        }
    }
    // The space of the dead chunks is used again, and a cleanup of the index frees the pages.
    execute(&mut s, &format!("INSERT INTO kept {fill}"));
    let toast = "SELECT pg_relation_size(reltoastrelid) FROM pg_class WHERE relname = 'kept'";
    assert_eq!(rows(&mut s, toast), [[Datum::Int8(409600)]]);
    execute(&mut s, "DELETE FROM kept");
    execute(&mut s, "VACUUM kept");
    assert_eq!(rows(&mut s, toast), [[Datum::Int8(0)]]);
}

#[test]
fn index_cleanup_off_remembers_the_dead_entry_of_a_row_that_moved() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE s (id int PRIMARY KEY, v text)");
    execute(&mut s, "INSERT INTO s SELECT g, repeat('x', 1900) FROM generate_series(1, 8) g");
    execute(&mut s, "UPDATE s SET v = repeat('y', 1900) WHERE id = 1");
    let pages = "SELECT relpages || ' ' || relallvisible FROM pg_class WHERE relname = 's'";
    for (cleanup, want) in [("off", "3 2"), ("off", "3 2"), ("on", "3 3")] {
        execute(&mut s, &format!("VACUUM (INDEX_CLEANUP {cleanup}) s"));
        assert_eq!(text(&mut s, pages), [want], "INDEX_CLEANUP {cleanup}");
    }
}

#[test]
fn rows_dead_before_an_index_was_built_do_not_hide_later_ones() {
    let (_db, mut s) = crate::support::open_main();
    // Numbers from PostgreSQL 18.6: VACUUM leaves a btree the pages its build allocated.
    for (table, ty, value, rows, bytes) in [("short", "int4", "g", 5000, 131072), ("long", "text", "repeat('x', 200) || g", 2000, 540672)] {
        let filled = format!("INSERT INTO {table} SELECT {value} FROM generate_series(1, {rows}) g");
        execute(&mut s, &format!("CREATE TABLE {table} (a {ty})"));
        execute(&mut s, &filled);
        execute(&mut s, &format!("DELETE FROM {table}"));
        execute(&mut s, &filled);
        execute(&mut s, &format!("CREATE INDEX ON {table} (a)"));
        assert_eq!(sizes(&mut s, table)[2], bytes, "{table} built");
        execute(&mut s, &format!("DELETE FROM {table}"));
        execute(&mut s, &format!("VACUUM (INDEX_CLEANUP on) {table}"));
        assert_eq!(sizes(&mut s, table)[2], bytes, "{table} vacuumed");
        execute(&mut s, &format!("TRUNCATE {table}"));
        assert_eq!(sizes(&mut s, table)[2], 8192, "{table} truncated");
    }
}

#[test]
fn an_unknown_fork_name_of_a_missing_relation_is_null() {
    let (_db, mut s) = crate::support::open_main();
    let missing = "SELECT pg_relation_size(0::oid, 'bogus'), pg_relation_size(999999::oid, 'bogus')";
    assert_eq!(rows(&mut s, missing), [[Datum::Null, Datum::Null]]);
    execute(&mut s, "CREATE TABLE forks (id int4)");
    for rel in ["forks", "pg_class", "pg_class_oid_index"] {
        let sql = format!("SELECT pg_relation_size('{rel}', 'bogus')");
        let refused = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((refused.sqlstate.code(), refused.message.as_str()), ("22023", "invalid fork name"), "{rel}");
    }
}

#[test]
fn system_catalog_index_and_total_sizes_are_positive() {
    let (_db, mut s) = crate::support::open_main();
    // CAT-49: system catalog indexes now return B-tree estimates instead of 0A000.
    for rel in ["pg_catalog.pg_class", "pg_catalog.pg_aggregate"] {
        let q = format!(
            "SELECT pg_relation_size('{rel}') > 0, pg_table_size('{rel}') > 0, \
             pg_indexes_size('{rel}') > 0, \
             pg_total_relation_size('{rel}') = pg_table_size('{rel}') + pg_indexes_size('{rel}')"
        );
        assert_eq!(
            rows(&mut s, &q),
            [[Datum::Bool(true), Datum::Bool(true), Datum::Bool(true), Datum::Bool(true)]],
            "{rel}"
        );
    }
    assert_eq!(rows(&mut s, "SELECT pg_relation_size('pg_class_oid_index') > 0"), [[Datum::Bool(true)]]);
    // A view has no index.
    assert_eq!(
        rows(&mut s, "SELECT pg_indexes_size('pg_tables'), pg_total_relation_size('pg_tables')"),
        [[Datum::Int8(0), Datum::Int8(0)]]
    );
    assert_eq!(rows(&mut s, "SELECT pg_database_size(current_database()) > 0"), [[Datum::Bool(true)]]);
}

/// PostgreSQL sums every database in a tablespace, including databases other than the current one
/// and compiled-in template databases.
#[test]
fn database_and_tablespace_sizes_include_other_databases() {
    let db = pgarbor::Database::in_memory().expect("database");
    let mut s = crate::support::session(&db, "main");
    let i64_val = |sess: &mut pgarbor::Session, sql: &str| match rows(sess, sql)[0][0] {
        Datum::Int8(n) => n,
        ref d => panic!("expected Int8 for {sql}, got {d:?}"),
    };
    let t0 = i64_val(&mut s, "SELECT pg_database_size('template0')");
    let t1 = i64_val(&mut s, "SELECT pg_database_size('template1')");
    let pg = i64_val(&mut s, "SELECT pg_database_size(current_database())");
    assert!(t0 > 0 && t1 > 0 && pg > 0);
    assert_eq!(i64_val(&mut s, "SELECT pg_tablespace_size('pg_default')"), pg + t0 + t1);

    execute(&mut s, "CREATE DATABASE other");
    let other_before = i64_val(&mut s, "SELECT pg_database_size('other')");
    let other_by_oid = i64_val(&mut s, "SELECT pg_database_size(oid) FROM pg_database WHERE datname = 'other'");
    assert!(other_before > 0);
    assert_eq!(other_before, other_by_oid);
    assert_eq!(i64_val(&mut s, "SELECT pg_tablespace_size('pg_default')"), pg + t0 + t1 + other_before);

    let mut other = crate::support::db_connect(&db, "other");
    execute(&mut other, "CREATE TABLE big (id int PRIMARY KEY, payload text)");
    execute(&mut other, "INSERT INTO big SELECT g, repeat('x', 500) FROM generate_series(1, 200) g");
    let big_size = i64_val(&mut other, "SELECT pg_total_relation_size('big')");
    drop(other);

    let other_after = i64_val(&mut s, "SELECT pg_database_size('other')");
    assert!(other_after >= other_before + big_size, "{other_after} < {other_before} + {big_size}");
    let default_after = i64_val(&mut s, "SELECT pg_tablespace_size('pg_default')");
    let sum_all = i64_val(&mut s, "SELECT sum(pg_database_size(oid))::bigint FROM pg_database");
    assert_eq!(default_after, sum_all);
}
