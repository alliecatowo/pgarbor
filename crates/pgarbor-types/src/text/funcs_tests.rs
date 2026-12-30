use super::*;

/// The strings it takes to reach this are too big for a test, so the check is called by itself.
#[test]
fn a_value_and_its_header_stay_under_the_allocation_limit() {
    assert!(check_value_size(1_073_741_819).is_ok());
    let refused = check_value_size(1_200_000_000).map_err(|e| e.into_inner().message);
    assert_eq!(refused, Err("invalid memory alloc request size 1200000004".to_string()));
    assert!(check_value_size(1_073_741_820).is_err());
}
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;

fn call(oid: u32, args: &[Datum], types: &[TypeId]) -> Result<Datum> {
    let env = crate::registry::builtin_env();
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env,
        io: &cfg,
        session: &sess,
        arg_types: types,
        result_type: TypeId::TEXT,
        collation: 0,
    };
    crate::func::implementation(oid)?.call(args, &ctx)
}

fn t(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

fn i(v: i32) -> Datum {
    Datum::Int4(v)
}

#[test]
fn normalize_hangul_compose_and_decompose() {
    let tt = [TypeId::TEXT, TypeId::TEXT];
    let nfc = |s: &str| call(4350, &[t(s), t("NFC")], &tt).ok();
    assert_eq!(nfc("\u{1100}\u{1161}"), Some(t("\u{AC00}")));
    assert_eq!(nfc("\u{AC00}\u{11A8}"), Some(t("\u{AC01}")));
    assert_eq!(nfc("\u{AC00}\u{11A7}"), Some(t("\u{AC00}\u{11A7}")));
    assert_eq!(call(4350, &[t("\u{AC01}"), t("NFD")], &tt).ok(), Some(t("\u{1100}\u{1161}\u{11A8}")));
    assert_eq!(nfc(""), Some(t("")));
    assert!(call(4350, &[t("x"), t("bogus")], &tt).is_err());
}

#[test]
fn substr_zero_start_and_negative_length() {
    assert_eq!(call(877, &[t("abc"), i(0), i(2)], &[]).unwrap(), t("a"));
    assert_eq!(call(877, &[t("abc"), i(1), i(-1)], &[]).unwrap_err().sqlstate, SqlState(*b"22011"));
    assert_eq!(call(883, &[t("abc"), i(2)], &[]).unwrap(), t("bc"));
}

#[test]
fn split_part_rules() {
    assert_eq!(call(2088, &[t("a,b,c"), t(","), i(-1)], &[]).unwrap(), t("c"));
    assert_eq!(call(2088, &[t("a,b,c"), t(","), i(2)], &[]).unwrap(), t("b"));
    assert_eq!(
        call(2088, &[t("a,b,c"), t(","), i(0)], &[]).unwrap_err().sqlstate,
        SqlState::INVALID_PARAMETER_VALUE
    );
}

#[test]
fn left_right_and_negative_counts() {
    assert_eq!(call(3060, &[t("abcd"), i(-1)], &[]).unwrap(), t("abc"));
    assert_eq!(call(3061, &[t("abcd"), i(2)], &[]).unwrap(), t("cd"));
    assert_eq!(call(3061, &[t("abcd"), i(-1)], &[]).unwrap(), t("bcd"));
    assert_eq!(call(3061, &[t("abc"), i(5)], &[]).unwrap(), t("abc"));
    // Value from PostgreSQL 18.7: the negation of INT_MIN no longer wraps, so it skips everything.
    assert_eq!(call(3061, &[t("abc"), i(i32::MIN)], &[]).unwrap(), t(""));
    assert_eq!(call(3061, &[t("abc"), i(i32::MIN + 1)], &[]).unwrap(), t(""));
}

#[test]
fn byte_comparisons_return_what_glibc_memcmp_does() {
    for (a, b, expected) in [("a", "e", -4), ("aa", "ae", -1), ("aaa", "aae", -4), ("aaa", "aea", -1), ("aaaa", "aaae", -1), ("ab", "e", -4)] {
        assert_eq!(str_cmp(a.as_bytes(), b.as_bytes()), expected, "{a} {b}");
    }
}

#[test]
fn pads() {
    assert_eq!(call(873, &[t("hi"), i(5), t("xy")], &[]).unwrap(), t("xyxhi"));
    assert_eq!(call(874, &[t("hi"), i(5), t("xy")], &[]).unwrap(), t("hixyx"));
    assert_eq!(call(879, &[t("hello"), i(2)], &[]).unwrap(), t("he"));
    assert_eq!(call(873, &[t("hi"), i(5), t("")], &[]).unwrap(), t("hi"));
}

#[test]
fn initcap_capitalizes_with_the_uppercase_mapping() {
    assert_eq!(call(872, &[t("\u{1c5} \u{1c6} \u{1fb3}")], &[]).unwrap(), t("\u{1c4} \u{1c4} \u{1fbc}"));
}

#[test]
fn case_mapping() {
    assert_eq!(
        call(872, &[t("hELLO wORLD-foo bar_baz")], &[]).unwrap(),
        t("Hello World-Foo Bar_Baz")
    );
    assert_eq!(call(871, &[t("stra\u{df}e")], &[]).unwrap(), t("STRA\u{df}E"));
    assert_eq!(call(870, &[t("ABC")], &[]).unwrap(), t("abc"));
}

#[test]
fn chr_and_ascii() {
    assert_eq!(call(1621, &[i(0)], &[]).unwrap_err().sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    assert_eq!(call(1621, &[i(233)], &[]).unwrap(), t("\u{e9}"));
    assert_eq!(call(1620, &[t("")], &[]).unwrap(), i(0));
}

#[test]
fn bpchar_semantics() {
    assert_eq!(call(1048, &[t("ab  "), t("ab")], &[]).unwrap(), Datum::Bool(true));
    assert_eq!(call(1318, &[t("ab  ")], &[]).unwrap(), i(2));
    assert_eq!(call(1375, &[t("ab  ")], &[]).unwrap(), i(4));
}

#[test]
fn char_conversions() {
    assert_eq!(
        call(78, &[i(200)], &[]).unwrap_err().sqlstate,
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE
    );
    assert_eq!(call(77, &[Datum::Char(200)], &[]).unwrap(), i(-56));
    assert_eq!(call(77, &[Datum::Char(0x41)], &[]).unwrap(), i(65));
}

#[test]
fn unistr_escapes() {
    assert_eq!(call(6198, &[t("\\0041\\+000042")], &[]).unwrap(), t("AB"));
    assert_eq!(call(6198, &[t("\\\\x")], &[]).unwrap(), t("\\x"));
    assert_eq!(call(6198, &[t("\\D83D\\DE00")], &[]).unwrap(), t("\u{1F600}"));
    assert_eq!(call(6198, &[t("\\zz")], &[]).unwrap_err().sqlstate, SqlState::SYNTAX_ERROR);
}

#[test]
fn translate_replace_and_position() {
    assert_eq!(call(878, &[t("12345"), t("143"), t("ax")], &[]).unwrap(), t("a2x5"));
    assert_eq!(call(2087, &[t("aXbX"), t("X"), t("-")], &[]).unwrap(), t("a-b-"));
    assert_eq!(call(849, &[t("hello"), t("ll")], &[]).unwrap(), i(3));
    assert_eq!(call(849, &[t("hello"), t("")], &[]).unwrap(), i(1));
}

#[test]
fn overlay_and_concat() {
    assert_eq!(call(1404, &[t("abcdef"), t("XY"), i(3), i(2)], &[]).unwrap(), t("abXYef"));
    assert_eq!(
        call(2003, &[t("x"), Datum::Int4(5)], &[TypeId::TEXT, TypeId::INT4]).unwrap(),
        t("x5")
    );
    assert_eq!(call(1811, &[t("abc")], &[]).unwrap(), i(24));
}

#[test]
fn hash_fixture() {
    assert_eq!(call(400, &[t("abc")], &[]).unwrap(), i(-785388649));
}

#[test]
fn raw_byte_utf8_string_functions_match_pg18() {
    let enc = encode_raw_bytes;
    let good = Datum::Text(enc(b"caf\xc3\xa9"));
    let trunc = Datum::Text(enc(b"caf\xc3"));
    let with_nul = Datum::Text(enc(b"caf\xc3\xa9\x00dcba"));
    let trunc_nul = Datum::Text(enc(b"caf\xc3\x00dcba"));
    // concat merges adjacent bytes canonically
    assert_eq!(call(1258, &[t("caf"), Datum::Text(enc(b"\xc3"))], &[]).unwrap(), trunc);
    assert_eq!(call(1258, &[Datum::Text(enc(b"\xc3")), Datum::Text(enc(b"\xa9"))], &[]).unwrap(), t("é"));
    // length (oid 1317 = textlen), octet_length (oid 1374 = textoctetlen)
    assert_eq!(call(1317, std::slice::from_ref(&good), &[]).unwrap(), i(4));
    assert_eq!(call(1317, std::slice::from_ref(&trunc), &[]).unwrap_err().message, "invalid byte sequence for encoding \"UTF8\": 0xc3");
    assert_eq!(call(1317, std::slice::from_ref(&with_nul), &[]).unwrap(), i(4));
    assert_eq!(call(1317, std::slice::from_ref(&trunc_nul), &[]).unwrap(), i(8));
    assert_eq!(call(1374, std::slice::from_ref(&trunc), &[]).unwrap(), i(4));
    assert_eq!(call(1374, std::slice::from_ref(&with_nul), &[]).unwrap(), i(10));
    assert_eq!(call(1374, std::slice::from_ref(&trunc_nul), &[]).unwrap(), i(9));
    // substr (oid 877)
    assert_eq!(call(877, &[trunc.clone(), i(1), i(3)], &[]).unwrap(), t("caf"));
    assert_eq!(call(877, &[trunc.clone(), i(1), i(4)], &[]).unwrap_err().message, "invalid byte sequence for encoding \"UTF8\": 0xc3");
    assert_eq!(call(877, &[with_nul.clone(), i(5), i(1)], &[]).unwrap(), t(""));
    assert_eq!(call(877, &[trunc_nul.clone(), i(4), i(1)], &[]).unwrap(), Datum::Text(enc(b"\xc3\x00")));
    assert_eq!(call(877, &[trunc_nul.clone(), i(5), i(1)], &[]).unwrap(), t("d"));
    // reverse (oid 3062)
    assert_eq!(call(3062, &[good], &[]).unwrap(), t("éfac"));
    assert_eq!(call(3062, &[trunc], &[]).unwrap_err().message, "invalid byte sequence for encoding \"UTF8\": 0xc3");
    assert_eq!(call(3062, std::slice::from_ref(&with_nul), &[]).unwrap(), Datum::Text(enc(b"abcd\x00\xc3\xa9fac")));
    let rev2 = call(3062, &[call(3062, std::slice::from_ref(&with_nul), &[]).unwrap()], &[]).unwrap();
    assert_eq!(rev2, with_nul);
    assert_eq!(call(3062, &[trunc_nul], &[]).unwrap(), Datum::Text(enc(b"abcd\xc3\x00fac")));
    // ascii (oid 1620)
    for bad in [
        &b"\xc3"[..], b"\xe2", b"\xe2\x82", b"\xf0", b"\xf0\x9f", b"\xf0\x9f\x98", b"\xc3\xff", b"\x80",
    ] {
        let e = call(1620, &[Datum::Text(enc(bad))], &[]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::CHARACTER_NOT_IN_REPERTOIRE);
        assert_eq!(e.message, "invalid byte sequence for encoding \"UTF8\"");
    }
    // toast slice case: incomplete char diagnosed iff inside requested substring
    let mut toast = "…".repeat(4000).into_bytes();
    toast.extend_from_slice(b"\xe2\x80");
    let toast_d = Datum::Text(enc(&toast));
    assert_eq!(call(877, &[toast_d.clone(), i(4000), i(1)], &[]).unwrap(), t("…"));
    assert_eq!(
        call(877, &[toast_d, i(4001), i(1)], &[]).unwrap_err().message,
        "invalid byte sequence for encoding \"UTF8\": 0xe2 0x80"
    );
}

#[test]
fn high_bit_char_is_its_octal_escape_as_text() {
    // PG: '\377'::"char"::text is the four characters \377 (char_text, the rules of charout).
    assert_eq!(char_to_string(0xff), "\\377");
    assert_eq!(char_to_string(0x80), "\\200");
    assert_eq!(char_to_string(0), "");
    assert_eq!(char_to_string(b'a'), "a");
}
