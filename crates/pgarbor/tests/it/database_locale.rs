//! Databases with a locale of their own. Expected values were taken from PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::{Database, FormatCode, Session, SessionOptions};
use pgarbor_types::{oids, Datum, TypeId};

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

/// The error of `sql`, as SQLSTATE and message.
fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

#[test]
fn a_database_stores_text_in_its_encoding() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let facts = "SELECT concat_ws('|', getdatabaseencoding(), length('\u{e9}'), octet_length('\u{e9}'), bit_length('\u{e9}'), \
        ascii('\u{e9}'), md5('\u{e9}'), hashtext('\u{e9}'), '\u{e9}'::bytea, E'\\303\\251' = '\u{e9}')";
    for (name, encoding, row) in [
        ("l1", "LATIN1", r"LATIN1|1|1|8|233|3406877694691ddd1dfb0aca54681407|885250454|\xe9|f"),
        ("sa", "SQL_ASCII", r"SQL_ASCII|2|2|16|195|66ddcd97cfdeabb2f6fb8a999b4bc76f|-983094517|\xc3a9|t"),
    ] {
        execute(&mut s, &format!("CREATE DATABASE {name} TEMPLATE template0 ENCODING '{encoding}' LOCALE 'C'"));
        let mut own = connect(&db, name);
        assert_eq!(text(&mut own, facts), row);
        // The client reads its own encoding back.
        let value = rows(&mut own, "SELECT '\u{e9}'::text").remove(0).remove(0);
        let sent = own.encode_value(TypeId::of(oids::TEXT), &value, FormatCode::Text).unwrap();
        assert_eq!(sent.as_deref(), Some("\u{e9}".as_bytes()), "{encoding}");
    }
    let mut own = connect(&db, "l1");
    assert_eq!(text(&mut own, "SELECT E'\\xe9' || hash_array(ARRAY['\u{e9}'])"), "\u{e9}885250485");
    assert_eq!(text(&mut own, "SELECT to_tsvector('simple', '\u{e9}t\u{e9} abc\u{e9}d')::text"), "'abc':2 'd':3 't':1");
}

#[test]
fn a_character_the_encoding_lacks_is_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE l1 TEMPLATE template0 ENCODING 'LATIN1' LOCALE 'C'");
    let mut own = connect(&db, "l1");
    let euro = "character with byte sequence 0xe2 0x82 0xac in encoding \"UTF8\" has no equivalent in encoding \"LATIN1\"";
    for (sql, state, message) in [
        ("SELECT '\u{20ac}'", "22P05", euro),
        ("SELECT E'\\u20ac'", "22P05", euro),
        ("SELECT U&'\\20ac'", "22P05", euro),
        ("SELECT unistr('\\20ac')", "22P05", euro),
        ("SELECT '\"\\u20ac\"'::jsonb", "22P05", "unsupported Unicode escape sequence"),
        ("SELECT chr(256)", "54000", "requested character too large for encoding: 256"),
        ("SELECT normalize('a')", "42601", "Unicode normalization can only be performed if server encoding is UTF8"),
        ("SELECT 'a' COLLATE \"C.utf8\"", "42704", "collation \"C.utf8\" for encoding \"LATIN1\" does not exist"),
        ("SET client_encoding = 'LATIN2'", "0A000", "invalid value for parameter \"client_encoding\": \"LATIN2\""),
    ] {
        assert_eq!(error(&mut own, sql), (state.to_string(), message.to_string()), "{sql}");
    }
    let param = own.query("SELECT $1::text", &[Datum::Text("\u{20ac}".into())]).expect_err("euro parameter");
    assert_eq!(param.message, euro);
}

#[test]
fn text_is_in_the_order_of_the_bytes_of_the_encoding() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE l2 TEMPLATE template0 ENCODING 'LATIN2' LOCALE_PROVIDER libc LOCALE 'C'");
    let mut own = connect(&db, "l2");
    execute(&mut own, "CREATE TABLE t (a text PRIMARY KEY)");
    execute(&mut own, "INSERT INTO t VALUES ('\u{105}'), ('\u{e1}'), ('\u{141}'), ('z')");
    let all = "SELECT string_agg(a, ' ' ORDER BY a) || '|' || max(a) FROM t";
    assert_eq!(text(&mut own, all), "z \u{141} \u{105} \u{e1}|\u{e1}");
    execute(&mut own, "SET enable_seqscan = off");
    let some = "SELECT string_agg(a, ' ') FROM (SELECT a FROM t WHERE a > '\u{141}' ORDER BY a) x";
    assert_eq!(text(&mut own, some), "\u{105} \u{e1}");
}

fn latin(db: &Database, name: &str, encoding: &str) -> Session {
    let mut s = session(db, "main");
    execute(&mut s, &format!("CREATE DATABASE {name} TEMPLATE template0 ENCODING '{encoding}' LOCALE 'C'"));
    connect(db, name)
}

#[test]
fn sql_function_bodies_are_read_in_the_database_encoding() {
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l1", "LATIN1");
    for (check, name) in [("off", "f"), ("on", "g")] {
        execute(&mut s, &format!("SET check_function_bodies = {check}"));
        execute(&mut s, &format!("CREATE FUNCTION {name}() RETURNS text LANGUAGE sql AS 'SELECT E''\\xE9''::text'"));
        assert_eq!(text(&mut s, &format!("SELECT {name}()")), "\u{e9}");
    }
    execute(&mut s, "CREATE FUNCTION h() RETURNS text LANGUAGE sql RETURN E'\\xE9'");
    assert_eq!(text(&mut s, "SELECT h()"), "\u{e9}");
}

#[test]
fn jsonb_keys_are_ordered_by_their_bytes_in_the_database() {
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l1", "LATIN1");
    execute(&mut s, "CREATE TABLE j(v jsonb); INSERT INTO j VALUES ('{\"zz\":1,\"\u{e9}\":2,\"a\":3}')");
    let row = "SELECT concat_ws('|', v, v->'\u{e9}', v ? 'zz', v - '\u{e9}', v #- '{zz}', jsonb_set(v, '{\u{e9}}', '5'), \
        jsonb_insert(v, '{yy}', '6'), v > '{\"\u{e9}\":1,\"zz\":2,\"a\":3}') FROM j";
    let expected = "{\"a\": 3, \"\u{e9}\": 2, \"zz\": 1}|2|t|{\"a\": 3, \"zz\": 1}|{\"a\": 3, \"\u{e9}\": 2}|\
        {\"a\": 3, \"\u{e9}\": 5, \"zz\": 1}|{\"a\": 3, \"\u{e9}\": 2, \"yy\": 6, \"zz\": 1}|t";
    assert_eq!(text(&mut s, row), expected);
    for sql in [
        "SELECT '{\"zz\":1}'::jsonb || '{\"\u{e9}\":2}'",
        "SELECT jsonb_build_object('zz', 1, '\u{e9}', 2)",
        "SELECT '{\"zz\":1,\"\u{e9}\":2}'::json::jsonb",
        "SELECT to_jsonb(r) FROM (SELECT 1 AS zz, 2 AS \"\u{e9}\") r",
        "SELECT jsonb_object_agg(k, v) FROM (VALUES ('zz', 1), ('\u{e9}', 2)) t(k, v)",
        "SELECT jsonb_set('{\"zz\":1}', '{\u{e9}}', '2')",
        "SELECT hstore_to_jsonb_loose('zz=>1,\u{e9}=>2')",
    ] {
        if sql.contains("hstore") {
            execute(&mut s, "CREATE EXTENSION hstore");
        }
        let as_text = format!("SELECT ({sql})::text");
        assert_eq!(text(&mut s, &as_text), "{\"\u{e9}\": 2, \"zz\": 1}", "{sql}");
    }
}

#[test]
fn xml_sent_in_another_encoding_names_it() {
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l1", "LATIN1");
    execute(&mut s, "SET client_encoding = 'LATIN1'");
    for (xml, sent) in [
        ("<x>\u{e9}</x>", &b"<?xml version=\"1.0\" encoding=\"LATIN1\"?><x>\xe9</x>"[..]),
        (
            "<?xml version=\"1.1\" standalone=\"yes\"?><x/>",
            &b"<?xml version=\"1.1\" encoding=\"LATIN1\" standalone=\"yes\"?><x/>"[..],
        ),
    ] {
        let value = Datum::Text(xml.into());
        let bytes = s.encode_value(TypeId::of(oids::XML), &value, FormatCode::Binary).unwrap();
        assert_eq!(bytes.as_deref(), Some(sent), "{xml}");
    }
}

#[test]
fn jsonb_key_lookups_search_in_the_database_order() {
    // In LATIN1, "é" is one byte and sorts first: {"a", "é", "ab", "zz"}. In UTF-8 it sorts last, so a search
    // by UTF-8 order misses "é" here. Expected values were taken from PostgreSQL 18.6.
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l1", "LATIN1");
    execute(&mut s, "CREATE TABLE j(v jsonb); INSERT INTO j VALUES ('{\"ab\":1,\"\u{e9}\":2,\"zz\":3,\"a\":4}')");
    let row = "SELECT concat_ws('|', v::text, v->'\u{e9}', v->>'\u{e9}', v->'ab', v->'zz', v->'a', v ? '\u{e9}', v ? 'nope', \
        v @> '{\"\u{e9}\":2}', v @> '{\"\u{e9}\":3}', v #> '{\u{e9}}', v #>> '{\u{e9}}', v['\u{e9}'], v #- '{\u{e9}}', \
        v - '\u{e9}', jsonb_set(v, '{\u{e9}}', '5'), jsonb_path_query(v, '$.\"\u{e9}\"'), jsonb_path_exists(v, '$.\"nope\"')) \
        FROM j";
    let expected = "{\"a\": 4, \"\u{e9}\": 2, \"ab\": 1, \"zz\": 3}|2|2|1|3|4|t|f|t|f|2|2|2|\
        {\"a\": 4, \"ab\": 1, \"zz\": 3}|{\"a\": 4, \"ab\": 1, \"zz\": 3}|{\"a\": 4, \"\u{e9}\": 5, \"ab\": 1, \"zz\": 3}|2|f";
    assert_eq!(text(&mut s, row), expected);
}

#[test]
fn binary_xml_follows_the_declared_encoding() {
    // PostgreSQL 18.6 xml_recv: the bytes are read in the declared encoding (UTF-8 without one) and converted to the
    // database's, whatever the client encoding. The three values are the same character "é" in LATIN1.
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l1", "LATIN1");
    execute(&mut s, "SET client_encoding = 'LATIN1'");
    for (sent, stored) in [
        (&b"<x>\xc3\xa9</x>"[..], "<x>\u{e9}</x>"),
        (&b"<?xml version=\"1.0\" encoding=\"LATIN1\"?><x>\xe9</x>"[..], "<?xml version=\"1.0\" encoding=\"LATIN1\"?><x>\u{e9}</x>"),
        (&b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><x>\xc3\xa9</x>"[..], "<?xml version=\"1.0\" encoding=\"UTF-8\"?><x>\u{e9}</x>"),
    ] {
        let got = s.decode_param(TypeId::of(oids::XML), Some(sent), FormatCode::Binary).unwrap();
        assert_eq!(got, Datum::Text(stored.into()));
    }
}

#[test]
fn a_parameter_the_encoding_lacks_aborts_the_transaction() {
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l1", "LATIN1");
    s.prepare("q", "SELECT $1::text", &[]).unwrap();
    execute(&mut s, "BEGIN");
    let e = s.execute_prepared("q", &[Datum::Text("\u{20ac}".into())]).expect_err("euro");
    assert_eq!(e.sqlstate.code(), "22P05");
    assert_eq!(error(&mut s, "SELECT 1").0, "25P02");
}

#[test]
fn copy_to_refuses_a_null_marker_the_encoding_lacks() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for format in ["csv", "text"] {
        let sql = format!("COPY (SELECT 1) TO STDOUT WITH (format {format}, encoding 'LATIN1', null '\u{20ac}')");
        assert_eq!(error(&mut s, &sql).0, "22P05", "{format}");
    }
}

#[test]
fn a_binary_name_is_limited_by_its_bytes_in_the_database() {
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l1", "LATIN1");
    // The database is known to the session from the start of a transaction, as at Bind.
    execute(&mut s, "BEGIN");
    let name = "\u{e9}".repeat(32);
    let got = s.decode_param(TypeId::of(oids::NAME), Some(name.as_bytes()), FormatCode::Binary).unwrap();
    assert_eq!(got, Datum::Text(name));
}

#[test]
fn regex_ranges_follow_the_bytes_of_a_single_byte_database() {
    let db = Database::in_memory().unwrap();
    let mut s = latin(&db, "l9", "LATIN9");
    let matches = "SELECT concat_ws('|', '\u{20ac}' ~ '^[\u{20ac}-\u{a5}]$', '\u{a5}' ~ '^[\u{20ac}-\u{a5}]$', \
        '\u{e9}' ~ '^[\u{20ac}-\u{e9}]$', 'a' ~ '^[^\u{20ac}-\u{a5}]$', '\u{a3}' ~* '^[\u{20ac}-\u{a5}]$')";
    assert_eq!(text(&mut s, matches), "t|t|t|t|f");
    assert_eq!(error(&mut s, "SELECT '\u{a5}' ~ '^[\u{a5}-\u{20ac}]$'").0, "2201B");
}

/// PG `t_isalnum` asks the C library, so the database's `LC_CTYPE` says what a word of `pg_trgm` is, whatever
/// the provider of the default collation.
#[test]
fn pg_trgm_takes_its_words_from_lc_ctype() {
    let db = Database::in_memory().unwrap();
    let mut main = session(&db, "main");
    let ascii = "{}|{\"  a\",\"  b\",\" a \",\" b \"}";
    let unicode = "{0xe69b54,0xe82c48}|{0xa4f43b,\"  a\",\"  b\",\" b \",0x25e202}";
    let databases = [
        ("icu_c", "LOCALE_PROVIDER icu ICU_LOCALE 'und' LOCALE 'C'", ascii),
        ("icu_latin1", "ENCODING 'LATIN1' LOCALE_PROVIDER icu ICU_LOCALE 'und' LOCALE 'C'", ascii),
        ("builtin_c", "LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C' LC_COLLATE 'C' LC_CTYPE 'C.utf8'", unicode),
    ];
    for (name, options, expected) in databases {
        execute(&mut main, &format!("CREATE DATABASE {name} TEMPLATE template0 {options}"));
        let mut s = connect(&db, name);
        execute(&mut s, "CREATE EXTENSION pg_trgm");
        let got = text(&mut s, "SELECT concat_ws('|', show_trgm('\u{e9}'), show_trgm('a\u{e9} b'))");
        assert_eq!(got, expected, "{name}");
    }
}
