//! Conversions between character sets (PG `conversion_procs/`). Every expected value is PostgreSQL 18.7's.

use crate::support;

use support::{execute, seen};

#[test]
fn convert_between_the_character_sets() {
    let (_db, mut s) = crate::support::open_main();
    for (sql, expected) in [
        ("select encode(convert_to('表示ソ', 'SJIS'), 'hex'), encode(convert_to('表示', 'EUC_JP'), 'hex')", "955c8ea6835c|c9bdbca8"),
        ("select convert_from('\\x955c', 'SJIS'), encode(convert('\\x955c', 'SJIS', 'EUC_JP'), 'hex')", "表|c9bd"),
        ("select encode(convert('\\x8ea2c1f6', 'EUC_TW', 'BIG5'), 'hex'), encode(convert('\\x92a0a1', 'MULE_INTERNAL', 'SJIS'), 'hex')", "dcd1|809f"),
        ("select encode(convert_to(U&'\\00E6\\0300a', 'EUC_JIS_2004'), 'hex'), encode(convert_to('€𐀀', 'GB18030'), 'hex')", "abc461|a2e390308130"),
        ("select convert_from('\\xabc4', 'EUC_JIS_2004'), encode(convert('\\xc0c1', 'KOI8R', 'MULE_INTERNAL'), 'hex')", "æ̀|8bc08bc1"),
        ("select convert_from('\\x95', 'SJIS')", "22021 invalid byte sequence for encoding \"SJIS\": 0x95"),
        ("select convert_to('é', 'SJIS')", "22P05 character with byte sequence 0xc3 0xa9 in encoding \"UTF8\" has no equivalent in encoding \"SJIS\""),
        ("select convert('\\x41', 'LATIN1', 'LATIN2')", "42883 default conversion function for encoding \"LATIN1\" to \"LATIN2\" does not exist"),
        ("select convert('\\x8ea1', 'MULE_INTERNAL', 'UTF8')", "42883 default conversion function for encoding \"MULE_INTERNAL\" to \"UTF8\" does not exist"),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
    execute(&mut s, "set client_encoding = 'SHIFT_JIS_2004'");
    assert!(seen(&mut s, "set client_encoding = 'MULE_INTERNAL'").starts_with("0A000 "));
}

#[test]
fn non_utf8_encoding_stress_roundtrips_lengths_and_rejections() {
    let (_db, mut s) = crate::support::open_main();

    // LATIN1: round-trip, exact bytes, lengths, untranslatable euro sign, NUL rejection.
    for (sql, expected) in [
        (
            "select encode(convert_to('café Ångström', 'LATIN1'), 'hex'), convert_from(convert_to('café Ångström', 'LATIN1'), 'LATIN1')",
            "636166e920c56e67737472f66d|café Ångström",
        ),
        (
            "select length(convert_to('café', 'LATIN1'), 'LATIN1'), octet_length(convert_to('café', 'LATIN1')), length(convert_from(convert_to('café', 'LATIN1'), 'LATIN1')), octet_length(convert_from(convert_to('café', 'LATIN1'), 'LATIN1'))",
            "4|4|4|5",
        ),
        (
            "select convert_to('€', 'LATIN1')",
            "22P05 character with byte sequence 0xe2 0x82 0xac in encoding \"UTF8\" has no equivalent in encoding \"LATIN1\"",
        ),
        (
            "select convert_from('\\x00', 'LATIN1')",
            "22021 invalid byte sequence for encoding \"LATIN1\": 0x00",
        ),
        (
            "select length('\\x610062'::bytea, 'LATIN1')",
            "22021 invalid byte sequence for encoding \"LATIN1\": 0x00",
        ),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }

    // WIN1252: round-trip (including 0x80..=0x9f punctuation/currency), lengths, unmapped/NUL rejection.
    for (sql, expected) in [
        (
            "select encode(convert_to('€100 — “ok”', 'WIN1252'), 'hex'), convert_from(convert_to('€100 — “ok”', 'WIN1252'), 'WIN1252')",
            "80313030209720936f6b94|€100 — “ok”",
        ),
        (
            "select length(convert_to('€—', 'WIN1252'), 'WIN1252'), octet_length(convert_to('€—', 'WIN1252')), length(convert_from(convert_to('€—', 'WIN1252'), 'WIN1252')), octet_length(convert_from(convert_to('€—', 'WIN1252'), 'WIN1252'))",
            "2|2|2|6",
        ),
        (
            "select convert_from('\\x81', 'WIN1252')",
            "22P05 character with byte sequence 0x81 in encoding \"WIN1252\" has no equivalent in encoding \"UTF8\"",
        ),
        (
            "select convert_from('\\x00', 'WIN1252')",
            "22021 invalid byte sequence for encoding \"WIN1252\": 0x00",
        ),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }

    // EUC_JP: 1-byte ASCII, 2-byte JIS X 0208, 2-byte SS2 halfwidth katakana, lengths, invalid bytes.
    for (sql, expected) in [
        (
            "select encode(convert_to('表示', 'EUC_JP'), 'hex'), convert_from(convert_to('表示', 'EUC_JP'), 'EUC_JP')",
            "c9bdbca8|表示",
        ),
        (
            "select encode(convert_to('Aｱｲ', 'EUC_JP'), 'hex'), convert_from(convert_to('Aｱｲ', 'EUC_JP'), 'EUC_JP')",
            "418eb18eb2|Aｱｲ",
        ),
        (
            "select length(convert_to('表示', 'EUC_JP'), 'EUC_JP'), octet_length(convert_to('表示', 'EUC_JP')), length(convert_from(convert_to('表示', 'EUC_JP'), 'EUC_JP')), octet_length(convert_from(convert_to('表示', 'EUC_JP'), 'EUC_JP'))",
            "2|4|2|6",
        ),
        (
            "select length('\\x418eb18eb2'::bytea, 'EUC_JP'), octet_length('\\x418eb18eb2'::bytea)",
            "3|5",
        ),
        (
            "select convert_from('\\x8e', 'EUC_JP')",
            "22021 invalid byte sequence for encoding \"EUC_JP\": 0x8e",
        ),
        (
            "select convert_from('\\x8f', 'EUC_JP')",
            "22021 invalid byte sequence for encoding \"EUC_JP\": 0x8f",
        ),
        (
            "select convert_from('\\xc9', 'EUC_JP')",
            "22021 invalid byte sequence for encoding \"EUC_JP\": 0xc9",
        ),
        (
            "select convert_from('\\xc920', 'EUC_JP')",
            "22021 invalid byte sequence for encoding \"EUC_JP\": 0xc9 0x20",
        ),
        (
            "select convert_from('\\x00', 'EUC_JP')",
            "22021 invalid byte sequence for encoding \"EUC_JP\": 0x00",
        ),
        (
            "select encode(convert_to('é', 'EUC_JP'), 'hex'), convert_from(convert_to('é', 'EUC_JP'), 'EUC_JP'), length(convert_to('é', 'EUC_JP'), 'EUC_JP'), octet_length(convert_to('é', 'EUC_JP'))",
            "8fabb1|é|1|3",
        ),
        (
            "select convert_to('€', 'EUC_JP')",
            "22P05 character with byte sequence 0xe2 0x82 0xac in encoding \"UTF8\" has no equivalent in encoding \"EUC_JP\"",
        ),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }

    // SQL_ASCII: pass-through for valid UTF-8/ASCII, invalid UTF-8 rejected on convert_from to UTF-8 DB, NUL rejection.
    for (sql, expected) in [
        (
            "select encode(convert_to('hello', 'SQL_ASCII'), 'hex'), convert_from(convert_to('hello', 'SQL_ASCII'), 'SQL_ASCII')",
            "68656c6c6f|hello",
        ),
        (
            "select encode(convert_to('café', 'SQL_ASCII'), 'hex'), convert_from(convert_to('café', 'SQL_ASCII'), 'SQL_ASCII')",
            "636166c3a9|café",
        ),
        (
            "select length(convert_to('café', 'SQL_ASCII'), 'SQL_ASCII'), octet_length(convert_to('café', 'SQL_ASCII')), length(convert_from('\\x636166c3a9'::bytea, 'SQL_ASCII')), octet_length(convert_from('\\x636166c3a9'::bytea, 'SQL_ASCII'))",
            "5|5|4|5",
        ),
        (
            "select convert_from('\\xff', 'SQL_ASCII')",
            "22021 invalid byte sequence for encoding \"UTF8\": 0xff",
        ),
        (
            "select convert_from('\\x00', 'SQL_ASCII')",
            "22021 invalid byte sequence for encoding \"SQL_ASCII\": 0x00",
        ),
        (
            "select length('\\x6100'::bytea, 'SQL_ASCII')",
            "22021 invalid byte sequence for encoding \"SQL_ASCII\": 0x00",
        ),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}
