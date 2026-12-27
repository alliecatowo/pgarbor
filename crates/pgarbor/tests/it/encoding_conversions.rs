//! Conversions between character sets (PG `conversion_procs/`). Every expected value is PostgreSQL 18.7's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn convert_between_the_character_sets() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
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
