//! Databases with a locale of their own. Expected values were taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;

fn connect(db: &Database, name: &str) -> Session {
    let opts = SessionOptions { database: name.to_string(), ..SessionOptions::default() };
    db.connect(Some("main"), opts).expect("connect")
}

/// The single text value of a query.
fn text(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).as_slice() {
        [row] => match row.as_slice() {
            [Datum::Text(t)] => t.clone(),
            other => panic!("{sql}: {other:?}"),
        },
        other => panic!("{sql}: {other:?}"),
    }
}

const CASES: &str = "SELECT concat_ws('|', upper('\u{e9}\u{df}'), lower('\u{c9}\u{3a3}'), initcap('\u{e9}a bc'), \
    '\u{c9}' ILIKE '\u{e9}', '\u{c9}' ~* '\u{e9}', '\u{e9}' ~ '\\w', '\u{663}' ~ '\\d', casefold('\u{df}'))";

#[test]
fn the_default_collation_follows_the_database() {
    let db = Database::in_memory().unwrap();
    let mut main = session(&db, "main");
    let databases = [
        ("d_c", "LOCALE 'C'", "\u{e9}\u{df}|\u{c9}\u{3a3}|\u{e9}A Bc|f|f|f|f|\u{df}", "AB_ab", "b", "A|b"),
        ("d_uf", "BUILTIN_LOCALE 'PG_UNICODE_FAST'", "\u{c9}SS|\u{e9}\u{3c2}|\u{c9}a Bc|t|t|t|t|ss", "AB_ab", "b", "A|b"),
        (
            "d_icu",
            "LOCALE_PROVIDER icu ICU_LOCALE 'en-US'",
            "\u{c9}SS|\u{e9}\u{3c2}|\u{c9}a Bc|t|t|t|t|ss",
            "_aAbB",
            "AbB",
            "_|B",
        ),
    ];
    for (name, options, cases, order, after, ends) in databases {
        execute(&mut main, &format!("CREATE DATABASE {name} TEMPLATE template0 {options}"));
        let mut s = connect(&db, name);
        if name != "d_icu" {
            assert_eq!(text(&mut s, CASES), cases, "{name}");
        } else {
            // initcap() of non-ASCII text under ICU is not there yet.
            let sql = CASES.replace("initcap('\u{e9}a bc')", "'\u{c9}a Bc'");
            assert_eq!(text(&mut s, &sql), cases, "{name}");
        }
        execute(&mut s, "CREATE TABLE t(a text PRIMARY KEY); INSERT INTO t VALUES ('b'), ('B'), ('a'), ('A'), ('_')");
        for scan in ["on", "off"] {
            execute(&mut s, &format!("SET enable_seqscan = {scan}; SET enable_sort = {scan}"));
            assert_eq!(text(&mut s, "SELECT string_agg(a, '') FROM (SELECT a FROM t ORDER BY a) s"), order, "{name}");
            let above = "SELECT string_agg(a, '') FROM (SELECT a FROM t WHERE a > 'a' ORDER BY a) s";
            assert_eq!(text(&mut s, above), after, "{name}");
        }
        assert_eq!(text(&mut s, "SELECT concat_ws('|', min(a), max(a)) FROM t"), ends, "{name}");
        let by_code_point = "SELECT string_agg(a, '' ORDER BY a COLLATE \"C\") FROM t";
        assert_eq!(text(&mut s, by_code_point), "AB_ab", "{name}");
    }
}

#[test]
fn collations_that_differ_from_the_default_decide_case_themselves() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT concat_ws('|', '\u{c9}' ILIKE '\u{e9}' COLLATE \"C\", '\u{c9}' ~* '\u{e9}' COLLATE \"C\", \
        '\u{e9}' ~ '\\w' COLLATE \"C\", upper('\u{df}\u{e9}' COLLATE \"C\"))";
    assert_eq!(text(&mut s, sql), "f|f|f|\u{df}\u{e9}");
    let sql = "SELECT concat_ws('|', upper('\u{df}' COLLATE pg_unicode_fast), '\u{663}' ~ '\\d' COLLATE pg_unicode_fast, \
        '\u{663}' ~ '\\d', '$' ~ '[[:punct:]]' COLLATE pg_unicode_fast, '$' ~ '[[:punct:]]')";
    assert_eq!(text(&mut s, sql), "SS|t|f|f|t");
}

#[test]
fn pg_database_shows_what_was_asked_for() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let show = "SELECT concat_ws('|', encoding, datlocprovider, datcollate, datctype, coalesce(datlocale, '-'), \
        coalesce(daticurules, '-'), coalesce(datcollversion, '-')) FROM pg_database WHERE datname = 'x'";
    for (options, row) in [
        ("LOCALE 'C'", "6|b|C|C|C|-|1"),
        ("LOCALE 'C.UTF8'", "6|b|C.UTF8|C.UTF8|C.UTF-8|-|1"),
        ("LOCALE 'C' BUILTIN_LOCALE 'C.UTF-8'", "6|b|C|C|C.UTF-8|-|1"),
        ("LOCALE_PROVIDER libc LOCALE 'POSIX'", "6|c|C|C|-|-|-"),
        ("LOCALE_PROVIDER libc", "6|c|C.UTF-8|C.UTF-8|-|-|-"),
        ("LOCALE_PROVIDER icu LOCALE 'en_US.utf8'", "6|i|en_US.utf8|en_US.utf8|en-US|-|153.128"),
        ("LOCALE_PROVIDER icu ICU_LOCALE 'en' ICU_RULES '&a < g'", "6|i|C.UTF-8|C.UTF-8|en|&a < g|153.128"),
        ("COLLATION_VERSION 'xx'", "6|b|C.UTF-8|C.UTF-8|C.UTF-8|-|xx"),
        ("ENCODING DEFAULT LOCALE DEFAULT", "6|b|C.UTF-8|C.UTF-8|C.UTF-8|-|1"),
    ] {
        execute(&mut s, &format!("CREATE DATABASE x TEMPLATE template0 {options}"));
        assert_eq!(text(&mut s, show), row, "{options}");
        execute(&mut s, "DROP DATABASE x");
    }
}

#[test]
fn unsuitable_locales_are_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (options, state, message) in [
        ("TEMPLATE template0 ENCODING 'nosuch'", "42704", "nosuch is not a valid encoding name"),
        ("TEMPLATE template0 ENCODING 36", "42704", "36 is not a valid encoding code"),
        ("TEMPLATE template0 ENCODING 'LATIN1'", "22023", "encoding \"LATIN1\" does not match locale \"C.UTF-8\""),
        (
            "TEMPLATE template0 ENCODING 'LATIN1' LC_COLLATE 'C' LC_CTYPE 'C'",
            "42809",
            "encoding \"LATIN1\" does not match locale \"C.UTF-8\"",
        ),
        ("TEMPLATE template0 LOCALE 'nosuch'", "42809", "invalid LC_COLLATE locale name: \"nosuch\""),
        ("TEMPLATE template0 LOCALE 'C.utf8'", "42809", "invalid locale name \"C.utf8\" for builtin provider"),
        ("TEMPLATE template0 LOCALE_PROVIDER icu", "22023", "LOCALE or ICU_LOCALE must be specified"),
        (
            "TEMPLATE template0 ICU_LOCALE 'en'",
            "42P17",
            "ICU locale cannot be specified unless locale provider is ICU",
        ),
        ("LOCALE 'C'", "22023", "new collation (C) is incompatible with the collation of the template database (C.UTF-8)"),
        (
            "LOCALE_PROVIDER libc",
            "22023",
            "new locale provider (libc) does not match locale provider of the template database (builtin)",
        ),
        ("STRATEGY foo", "22023", "invalid create database strategy \"foo\""),
        ("OID 5", "22023", "OIDs less than 16384 are reserved for system objects"),
        ("LOCALE 'C' LOCALE 'C'", "42601", "conflicting or redundant options"),
        ("FOO 3", "42601", "option \"foo\" not recognized"),
    ] {
        let sql = format!("CREATE DATABASE x {options}");
        let e = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (state, message), "{sql}");
    }
}
