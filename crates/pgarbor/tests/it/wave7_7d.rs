//! Wave 7 Lane 7d: PG 18.7 `encoding.sql` parity (`test_text_to_wchars`, `test_wchars_to_text`,
//! raw-byte text handling for invalid UTF-8 and embedded NULs, and strict UTF-8 client validation).
#[cfg(feature = "regress-library")]
use crate::support::{execute, rows, seen, session};
#[cfg(feature = "regress-library")]
use pgarbor::Database;
use pgarbor_types::context::IoConfig;
use pgarbor_types::text::encoding;
#[cfg(feature = "regress-library")]
use pgarbor_types::Datum;
use pgarbor_types::{io, registry, TypeId};

#[cfg(feature = "regress-library")]
fn displayed_row(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    let cfg = IoConfig::default();
    let io_ctx = pgarbor_types::context::IoCtx::new(registry::builtin_env(), &cfg);
    rows(s, sql)
        .into_iter()
        .next()
        .expect("one row")
        .into_iter()
        .map(|d| match d {
            Datum::Text(_) => io::output(&io_ctx, TypeId::TEXT, &d).expect("text output"),
            Datum::Bytea(_) => io::output(&io_ctx, TypeId::BYTEA, &d).expect("bytea output"),
            Datum::Array(_) => io::output(&io_ctx, TypeId::INT4_ARRAY, &d).expect("int4[] output"),
            Datum::Int4(n) => n.to_string(),
            Datum::Bool(b) => if b { "t" } else { "f" }.to_string(),
            other => panic!("unexpected datum: {other:?}"),
        })
        .collect()
}

#[cfg(feature = "regress-library")]
#[test]
fn encoding_regress_invalid_utf8_nul_and_mblen() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FUNCTION test_bytea_to_text(bytea) RETURNS text AS 'regress' LANGUAGE C STRICT",
        "CREATE FUNCTION test_text_to_bytea(text) RETURNS bytea AS 'regress' LANGUAGE C STRICT",
        "CREATE FUNCTION test_mblen_func(text, text, text, int) RETURNS int AS 'regress' LANGUAGE C STRICT",
        "CREATE FUNCTION test_text_to_wchars(text, text) RETURNS int[] AS 'regress' LANGUAGE C STRICT",
        "CREATE FUNCTION test_wchars_to_text(text, int[]) RETURNS text AS 'regress' LANGUAGE C STRICT",
        "CREATE FUNCTION test_valid_server_encoding(text) RETURNS boolean AS 'regress' LANGUAGE C STRICT",
        "CREATE TABLE regress_encoding(good text, truncated text, with_nul text, truncated_with_nul text)",
        "INSERT INTO regress_encoding VALUES (\
            'café',\
            'caf' || test_bytea_to_text('\\xc3'),\
            'café' || test_bytea_to_text('\\x00') || 'dcba',\
            'caf' || test_bytea_to_text('\\xc300') || 'dcba')",
    ] {
        execute(&mut s, sql);
    }

    assert_eq!(
        displayed_row(&mut s, "SELECT good, truncated, with_nul FROM regress_encoding"),
        vec!["café", "caf", "café"]
    );
    assert_eq!(seen(&mut s, "SELECT length(good) FROM regress_encoding"), "4");
    assert_eq!(seen(&mut s, "SELECT substring(good, 3, 1) FROM regress_encoding"), "f");
    assert_eq!(seen(&mut s, "SELECT substring(good, 4, 1) FROM regress_encoding"), "é");
    assert_eq!(seen(&mut s, "SELECT regexp_replace(good, '^caf(.)$', '\\1') FROM regress_encoding"), "é");
    assert_eq!(seen(&mut s, "SELECT reverse(good) FROM regress_encoding"), "éfac");

    // truncated
    assert_eq!(
        seen(&mut s, "SELECT length(truncated) FROM regress_encoding"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3"
    );
    assert_eq!(seen(&mut s, "SELECT substring(truncated, 1, 3) FROM regress_encoding"), "caf");
    assert_eq!(
        seen(&mut s, "SELECT substring(truncated, 1, 4) FROM regress_encoding"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3"
    );
    assert_eq!(
        seen(&mut s, "SELECT reverse(truncated) FROM regress_encoding"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3"
    );
    assert_eq!(
        displayed_row(&mut s, "SELECT regexp_replace(truncated, '^caf(.)$', '\\1') FROM regress_encoding"),
        vec!["caf"]
    );

    // with_nul
    assert_eq!(seen(&mut s, "SELECT length(with_nul) FROM regress_encoding"), "4");
    assert_eq!(seen(&mut s, "SELECT substring(with_nul, 3, 1) FROM regress_encoding"), "f");
    assert_eq!(seen(&mut s, "SELECT substring(with_nul, 4, 1) FROM regress_encoding"), "é");
    assert_eq!(displayed_row(&mut s, "SELECT substring(with_nul, 5, 1) FROM regress_encoding"), vec![""]);
    assert_eq!(
        displayed_row(&mut s, "SELECT convert_to(substring(with_nul, 5, 1), 'UTF8') FROM regress_encoding"),
        vec!["\\x"]
    );
    assert_eq!(seen(&mut s, "SELECT regexp_replace(with_nul, '^caf(.)$', '\\1') FROM regress_encoding"), "é");
    assert_eq!(
        displayed_row(&mut s, "SELECT with_nul, reverse(with_nul), reverse(reverse(with_nul)) FROM regress_encoding"),
        vec!["café", "abcd", "café"]
    );

    // truncated_with_nul
    assert_eq!(seen(&mut s, "SELECT length(truncated_with_nul) FROM regress_encoding"), "8");
    assert_eq!(seen(&mut s, "SELECT substring(truncated_with_nul, 3, 1) FROM regress_encoding"), "f");
    assert_eq!(displayed_row(&mut s, "SELECT substring(truncated_with_nul, 4, 1) FROM regress_encoding"), vec![""]);
    assert_eq!(
        seen(&mut s, "SELECT convert_to(substring(truncated_with_nul, 4, 1), 'UTF8') FROM regress_encoding"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3 0x00"
    );
    assert_eq!(seen(&mut s, "SELECT substring(truncated_with_nul, 5, 1) FROM regress_encoding"), "d");
    assert_eq!(
        seen(&mut s, "SELECT regexp_replace(truncated_with_nul, '^caf(.)dcba$', '\\1') = test_bytea_to_text('\\xc300') FROM regress_encoding"),
        "t"
    );
    assert_eq!(displayed_row(&mut s, "SELECT reverse(truncated_with_nul) FROM regress_encoding"), vec!["abcd"]);

    // test_mblen_func
    assert_eq!(seen(&mut s, "SELECT test_mblen_func('pg_mblen_unbounded', 'UTF8', truncated, 3) FROM regress_encoding"), "2");
    assert_eq!(
        seen(&mut s, "SELECT test_mblen_func('pg_mblen_with_len', 'UTF8', truncated, 3) FROM regress_encoding"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3"
    );
    assert_eq!(
        seen(&mut s, "SELECT test_mblen_func('pg_mblen_range', 'UTF8', truncated, 3) FROM regress_encoding"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3"
    );
    assert_eq!(seen(&mut s, "SELECT test_mblen_func('pg_mblen_unbounded', 'UTF8', truncated_with_nul, 3) FROM regress_encoding"), "2");
    assert_eq!(seen(&mut s, "SELECT test_mblen_func('pg_encoding_mblen', 'GB18030', truncated_with_nul, 3) FROM regress_encoding"), "2");
    assert_eq!(
        seen(&mut s, "SELECT test_mblen_func('pg_mblen_cstr', 'UTF8', truncated_with_nul, 3) FROM regress_encoding"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3"
    );

    // toast slices
    execute(&mut s, "CREATE TABLE toast_3b_utf8 (c text)");
    execute(&mut s, "INSERT INTO toast_3b_utf8 VALUES (repeat(U&'\\2026', 4000))");
    assert_eq!(seen(&mut s, "SELECT SUBSTRING(c FROM 1 FOR 1) FROM toast_3b_utf8"), "…");
    assert_eq!(seen(&mut s, "SELECT SUBSTRING(c FROM 4001 FOR 1) FROM toast_3b_utf8"), "");
    execute(&mut s, "UPDATE toast_3b_utf8 SET c = c || test_bytea_to_text('\\xe280')");
    assert_eq!(seen(&mut s, "SELECT SUBSTRING(c FROM 4000 FOR 1) FROM toast_3b_utf8"), "…");
    assert_eq!(
        seen(&mut s, "SELECT SUBSTRING(c FROM 4001 FOR 1) FROM toast_3b_utf8"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xe2 0x80"
    );
    execute(&mut s, "ALTER TABLE toast_3b_utf8 RENAME TO toast_4b_utf8");
    execute(&mut s, "UPDATE toast_4b_utf8 SET c = repeat(U&'\\+01F680', 3000)");
    assert_eq!(seen(&mut s, "SELECT SUBSTRING(c FROM 3000 FOR 1) FROM toast_4b_utf8"), "🚀");

    // ascii() errors omit trailing hex bytes
    for hex in ["\\xc3", "\\xe2", "\\xe282", "\\xf0", "\\xf09f", "\\xf09f98", "\\xc3ff", "\\x80"] {
        assert_eq!(
            seen(&mut s, &format!("SELECT ascii(test_bytea_to_text('{hex}'))")),
            "22021 invalid byte sequence for encoding \"UTF8\"",
            "{hex}"
        );
    }

    // wchar conversion round-trips
    execute(&mut s, "CREATE FUNCTION test_encoding(encoding text, description text, input bytea) \
        RETURNS VOID LANGUAGE plpgsql AS $$ \
        DECLARE prefix text; wchars int[]; round_trip bytea; result text; \
        BEGIN \
          prefix := rpad(encoding || ' ' || description || ':', 28); \
          IF test_valid_server_encoding(encoding) THEN \
            wchars := test_text_to_wchars(encoding, test_bytea_to_text(input)); \
            round_trip = test_text_to_bytea(test_wchars_to_text(encoding, wchars)); \
            if input = round_trip then result := 'OK'; \
            elsif length(input) > length(round_trip) and round_trip = substr(input, 1, length(round_trip)) then result := 'truncated'; \
            else result := 'failed'; end if; \
            RAISE NOTICE '% % -> % -> % = %', prefix, input, wchars, round_trip, result; \
          END IF; \
        END; $$");
    assert_eq!(
        displayed_row(&mut s, "SELECT test_text_to_wchars('EUC_TW', test_bytea_to_text('\\x8e020304'))"),
        vec!["{-1912470780}"]
    );
    assert_eq!(
        displayed_row(&mut s, "SELECT test_text_to_bytea(test_wchars_to_text('UTF8', ARRAY[251, 130]))"),
        vec!["\\xc3bbc282"]
    );
    assert_eq!(
        seen(&mut s, "SELECT octet_length('caf' || test_bytea_to_text('\\xc300'))"),
        "5"
    );
    assert_eq!(
        seen(&mut s, "SELECT test_bytea_to_text('\\xc3') LIKE '%'"),
        "t"
    );
    assert_eq!(
        seen(&mut s, "SELECT ('a' || test_bytea_to_text('\\xc3')) LIKE 'a_'"),
        "22021 invalid byte sequence for encoding \"UTF8\": 0xc3"
    );
}

#[test]
fn strict_utf8_client_input_stays_enforced() {
    let cfg = IoConfig::default();
    let io_ctx = pgarbor_types::context::IoCtx::new(registry::builtin_env(), &cfg);
    assert_eq!(
        io::input(&io_ctx, TypeId::TEXT, "a\0b").unwrap_err().message,
        "invalid byte sequence for encoding \"UTF8\": 0x00"
    );
    assert_eq!(
        io::recv(&io_ctx, TypeId::TEXT, &[0xc3]).unwrap_err().message,
        "invalid byte sequence for encoding \"UTF8\": 0xc3"
    );
    assert_eq!(encoding::server_bytes(encoding::UTF8, "café").as_ref(), "café".as_bytes());
}
