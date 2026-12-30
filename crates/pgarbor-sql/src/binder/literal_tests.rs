use super::*;
use pgarbor_types::oids;
use pgarbor_types::text::encoding::UTF8;

#[test]
fn escape_errors_point_at_the_offending_escape() {
    // `SELECT E'wrong: \udb99xy';`: PostgreSQL's caret is under the `x`.
    let e = decode_escape_string(r"wrong: \udb99xy", UTF8, Some(8)).expect_err("lone surrogate");
    assert_eq!((e.message.as_str(), e.position), ("invalid Unicode surrogate pair at or near \"x\"", Some(23)));
    let e = decode_escape_string(r"wrong: \udb99", UTF8, Some(8)).expect_err("lone surrogate");
    assert_eq!(e.message, "invalid Unicode surrogate pair at or near \"'\"");
    let e = decode_escape_string(r"wrong: \u061", UTF8, Some(8)).expect_err("short escape");
    assert_eq!((e.message.as_str(), e.position), ("invalid Unicode escape", Some(17)));
}

fn number(text: &str, negate: bool) -> (Datum, TypeId) {
    number_to_const(text, negate).expect("numeric literal must classify")
}

fn numeric_dscale(d: &Datum) -> i64 {
    match d {
        Datum::Numeric(n) => n.dscale(),
        _ => -1,
    }
}

#[test]
fn integer_literals_pick_narrowest_type() {
    let (d, t) = number("2147483647", false);
    assert!(matches!(d, Datum::Int4(2147483647)));
    assert_eq!(t.oid, oids::INT4);

    let (d, t) = number("2147483648", false);
    assert!(matches!(d, Datum::Int8(2147483648)));
    assert_eq!(t.oid, oids::INT8);

    let (d, t) = number("9223372036854775808", false);
    assert!(matches!(d, Datum::Numeric(_)));
    assert_eq!(t.oid, oids::NUMERIC);
}

#[test]
fn negative_literal_folds_sign_before_classification() {
    let (d, t) = number("2147483648", true);
    assert!(matches!(d, Datum::Int4(i32::MIN)));
    assert_eq!(t.oid, oids::INT4);

    let (d, t) = number("9223372036854775808", true);
    assert!(matches!(d, Datum::Int8(i64::MIN)));
    assert_eq!(t.oid, oids::INT8);
}

#[test]
fn decimal_literals_are_numeric_with_text_scale() {
    let (d, t) = number("1.50", false);
    assert_eq!(t.oid, oids::NUMERIC);
    assert_eq!(numeric_dscale(&d), 2);

    let (d, t) = number("1e3", false);
    assert_eq!(t.oid, oids::NUMERIC);
    assert_eq!(numeric_dscale(&d), 0);
}

#[test]
fn radix_and_underscore_literals() {
    assert!(matches!(number("0x1F", false).0, Datum::Int4(31)));
    assert!(matches!(number("0o17", false).0, Datum::Int4(15)));
    assert!(matches!(number("0b101", false).0, Datum::Int4(5)));
    assert!(matches!(number("1_000", false).0, Datum::Int4(1000)));
    assert!(matches!(number("0xFFFFFFFF", false).0, Datum::Int8(4294967295)));
    assert!(matches!(number("0xFF_FF", false).0, Datum::Int4(65535)));
}

#[test]
fn bad_literals_are_rejected() {
    assert!(number_to_const("0x", false).is_err());
    assert!(number_to_const("1__0", false).is_err());
    assert!(number_to_const("1_", false).is_err());
    assert!(number_to_const("0b102", false).is_err());
}

#[test]
fn escape_string_decodes_control_and_octal_hex() {
    assert_eq!(decode_escape_string(r"a\nb", UTF8, None).expect("decode"), "a\nb");
    assert_eq!(decode_escape_string(r"\t\r\b\f", UTF8, None).expect("decode"), "\t\r\u{8}\u{c}");
    assert_eq!(decode_escape_string(r"\101", UTF8, None).expect("decode"), "A");
    assert_eq!(decode_escape_string(r"\x41", UTF8, None).expect("decode"), "A");
    assert_eq!(decode_escape_string(r"\xg", UTF8, None).expect("decode"), "xg");
    assert_eq!(decode_escape_string(r"\q", UTF8, None).expect("decode"), "q");
    assert_eq!(decode_escape_string(r"\\\'", UTF8, None).expect("decode"), "\\'");
    assert_eq!(decode_escape_string("''", UTF8, None).expect("decode"), "'");
}

#[test]
fn escape_string_unicode_and_surrogates() {
    assert_eq!(decode_escape_string(r"é", UTF8, None).expect("decode"), "\u{e9}");
    assert_eq!(decode_escape_string(r"\U0001F600", UTF8, None).expect("decode"), "\u{1F600}");
    assert_eq!(decode_escape_string(r"😀", UTF8, None).expect("decode"), "\u{1F600}");
    assert!(decode_escape_string(r"\uD83D", UTF8, None).is_err());
    assert!(decode_escape_string(r"\uDE00", UTF8, None).is_err());
    assert!(decode_escape_string(r"\u0000", UTF8, None).is_err());
    assert!(decode_escape_string(r"\U00110000", UTF8, None).is_err());
    assert!(decode_escape_string(r"\u12", UTF8, None).is_err());
}

#[test]
fn escape_string_invalid_bytes_and_nul() {
    assert!(decode_escape_string(r"\xff", UTF8, None).is_err());
    assert!(decode_escape_string(r"\000", UTF8, None).is_err());
    assert_eq!(decode_escape_string(r"\xc3\xa9", UTF8, None).expect("decode"), "\u{e9}");
}

#[test]
fn unicode_string_escapes() {
    assert_eq!(decode_u_body(r"\0041", '\\', UTF8).expect("decode"), "A");
    assert_eq!(decode_u_body(r"\+01F600", '\\', UTF8).expect("decode"), "\u{1F600}");
    assert_eq!(decode_u_body(r"\\", '\\', UTF8).expect("decode"), "\\");
    assert_eq!(decode_u_body(r"\d83d\de00", '\\', UTF8).expect("decode"), "\u{1F600}");
    assert!(decode_u_body(r"\d83d", '\\', UTF8).is_err());
    assert!(decode_u_body(r"\zz", '\\', UTF8).is_err());
    assert_eq!(decode_u_body("a!!b", '!', UTF8).expect("decode"), "a!b");
    assert_eq!(decode_u_body(r"\0041", '!', UTF8).expect("decode"), "\\0041");
}
