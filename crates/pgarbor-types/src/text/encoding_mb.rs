//! The multibyte client encodings of PostgreSQL (`wchar.c`): how long a character is (`pg_*_mblen`), whether
//! a byte sequence is a valid character (`pg_*_verifychar`), and the conversion tables to and from UTF-8.
//!
//! Only conversion tables for the East Asian encodings listed in [`has_table`] exist; the others verify but do
//! not convert, and the caller reports them as unimplemented.

use super::encoding_mb_data::{MB_FROM_UNICODE, MB_TO_UNICODE};

pub const EUC_JP: i32 = 1;
pub const EUC_CN: i32 = 2;
pub const EUC_KR: i32 = 3;
pub const EUC_TW: i32 = 4;
pub const EUC_JIS_2004: i32 = 5;
pub const SJIS: i32 = 35;
pub const BIG5: i32 = 36;
pub const GBK: i32 = 37;
pub const UHC: i32 = 38;
pub const GB18030: i32 = 39;
pub const JOHAB: i32 = 40;
pub const SHIFT_JIS_2004: i32 = 41;

/// Whether `encoding` is a multibyte encoding that PGArbor can verify.
pub fn is_multibyte(encoding: i32) -> bool {
    matches!(
        encoding,
        EUC_JP | EUC_CN | EUC_KR | EUC_TW | EUC_JIS_2004 | SJIS | BIG5 | GBK | UHC | GB18030 | JOHAB | SHIFT_JIS_2004
    )
}

/// Whether PGArbor has conversion tables to and from UTF-8 for `encoding`.
pub fn has_table(encoding: i32) -> bool {
    MB_TO_UNICODE.iter().any(|(e, _)| *e == encoding)
}

fn high(c: u8) -> bool {
    c >= 0x80
}

fn euc_range(c: u8) -> bool {
    (0xa1..=0xfe).contains(&c)
}

/// PG `pg_euc_mblen`, also used by EUC_JP, EUC_KR and JOHAB.
fn euc_mblen(c: u8) -> usize {
    match c {
        0x8e => 2,
        0x8f => 3,
        _ if high(c) => 2,
        _ => 1,
    }
}

/// The length PostgreSQL announces for the character that starts with `s` (PG `pg_*_mblen`). A byte missing
/// after the lead byte counts as zero, as it does in C.
pub fn mblen(encoding: i32, s: &[u8]) -> usize {
    let Some(&c) = s.first() else { return 0 };
    let second = s.get(1).copied().unwrap_or(0);
    match encoding {
        EUC_JP | EUC_JIS_2004 | EUC_KR | JOHAB => euc_mblen(c),
        EUC_CN => match c {
            0x8e | 0x8f => 3,
            _ if high(c) => 2,
            _ => 1,
        },
        EUC_TW => match c {
            0x8e => 4,
            0x8f => 3,
            _ if high(c) => 2,
            _ => 1,
        },
        SJIS | SHIFT_JIS_2004 => match c {
            0xa1..=0xdf => 1,
            _ if high(c) => 2,
            _ => 1,
        },
        BIG5 | GBK | UHC => {
            if high(c) {
                2
            } else {
                1
            }
        }
        GB18030 => {
            if !high(c) {
                1
            } else if (0x30..=0x39).contains(&second) {
                4
            } else {
                2
            }
        }
        _ => 1,
    }
}

/// The length of the valid character at the start of `s`, or `None` if there is none (PG `pg_*_verifychar`).
/// `s` is not empty and does not start with NUL.
fn verifychar(encoding: i32, s: &[u8]) -> Option<usize> {
    let c = *s.first()?;
    match encoding {
        EUC_JP | EUC_JIS_2004 => match c {
            0x8e => (0xa1..=0xdf).contains(s.get(1)?).then_some(2),
            0x8f => (euc_range(*s.get(1)?) && euc_range(*s.get(2)?)).then_some(3),
            _ if high(c) => (euc_range(c) && euc_range(*s.get(1)?)).then_some(2),
            _ => Some(1),
        },
        EUC_KR | EUC_CN => {
            if high(c) {
                (euc_range(c) && euc_range(*s.get(1)?)).then_some(2)
            } else {
                Some(1)
            }
        }
        EUC_TW => match c {
            0x8e => {
                ((0xa1..=0xa7).contains(s.get(1)?) && euc_range(*s.get(2)?) && euc_range(*s.get(3)?)).then_some(4)
            }
            0x8f => None,
            _ if high(c) => euc_range(*s.get(1)?).then_some(2),
            _ => Some(1),
        },
        JOHAB => {
            let l = euc_mblen(c);
            if !high(c) {
                return Some(1);
            }
            s.get(1..l)?.iter().all(|&b| euc_range(b)).then_some(l)
        }
        SJIS | SHIFT_JIS_2004 => {
            let l = mblen(encoding, s);
            if l == 1 {
                return Some(1);
            }
            let (c1, c2) = (c, *s.get(1)?);
            let head = (0x81..=0x9f).contains(&c1) || (0xe0..=0xfc).contains(&c1);
            let tail = (0x40..=0x7e).contains(&c2) || (0x80..=0xfc).contains(&c2);
            (head && tail).then_some(2)
        }
        BIG5 | GBK | UHC => {
            let l = mblen(encoding, s);
            let trail = s.get(1..l)?;
            // PG rejects the one sequence 0x8d 0x20 and any NUL inside a character.
            if l == 2 && c == 0x8d && trail[0] == b' ' || trail.contains(&0) {
                return None;
            }
            Some(l)
        }
        GB18030 => {
            if !high(c) {
                Some(1)
            } else if s.len() >= 4 && (0x30..=0x39).contains(&s[1]) {
                let ok = (0x81..=0xfe).contains(&c)
                    && (0x81..=0xfe).contains(&s[2])
                    && (0x30..=0x39).contains(&s[3]);
                ok.then_some(4)
            } else if s.len() >= 2 && (0x81..=0xfe).contains(&c) {
                let c2 = s[1];
                ((0x40..=0x7e).contains(&c2) || (0x80..=0xfe).contains(&c2)).then_some(2)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Checks that `bytes` are valid characters of the multibyte `encoding` (PG `pg_verify_mbstr`). Returns the
/// number of characters, or the offset of the first invalid one.
pub fn check(encoding: i32, bytes: &[u8]) -> Result<usize, usize> {
    let mut at = 0;
    let mut chars = 0;
    while at < bytes.len() {
        let l = match bytes[at] {
            0 => return Err(at),
            c if c < 0x80 => 1,
            _ => verifychar(encoding, &bytes[at..]).ok_or(at)?,
        };
        at += l;
        chars += 1;
    }
    Ok(chars)
}

/// Looks `key` up in flat `(key, value)` pairs sorted by key.
fn lookup(pairs: &[u32], key: u32) -> Option<u32> {
    let (mut lo, mut hi) = (0, pairs.len() / 2);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let k = *pairs.get(2 * mid)?;
        if k == key {
            return pairs.get(2 * mid + 1).copied();
        }
        if k < key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

/// The code of the character `key` (its bytes as a big-endian number) in Unicode, if the table has it.
pub fn to_unicode(encoding: i32, key: u32) -> Option<u32> {
    let pairs = MB_TO_UNICODE.iter().find(|(e, _)| *e == encoding)?.1;
    lookup(pairs, key)
}

/// The bytes (as a big-endian number) PostgreSQL uses for the Unicode code point `code` in `encoding`.
pub fn from_unicode(encoding: i32, code: u32) -> Option<u32> {
    let pairs = MB_FROM_UNICODE.iter().find(|(e, _)| *e == encoding)?.1;
    lookup(pairs, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn euc_jp_rejects_utf8_bytes_with_values_from_postgresql() {
        // PostgreSQL 18.6: invalid byte sequence for encoding "EUC_JP": 0xe3 0x81 (the offset is 0).
        assert_eq!(check(EUC_JP, &[0xe3, 0x81, 0x82]), Err(0));
        assert_eq!(check(EUC_JP, &[0xa4, 0xa2]), Ok(1));
        assert_eq!(check(EUC_KR, &[b'a', 0xbc, 0xf6]), Ok(2));
        assert_eq!(check(EUC_KR, &[b'a', 0xbc, 0x20]), Err(1));
    }

    #[test]
    fn euc_kr_hangul_maps_to_utf8() {
        // convert_from('\xbcf6', 'EUC_KR') is U+C218 in PostgreSQL 18.6.
        assert_eq!(to_unicode(EUC_KR, 0xbcf6), Some(0xc218));
        assert_eq!(from_unicode(EUC_KR, 0xc218), Some(0xbcf6));
        assert_eq!(to_unicode(EUC_KR, 0x0001), None);
    }

    #[test]
    fn mblen_follows_the_lead_byte() {
        assert_eq!(mblen(EUC_JP, &[0x8f, 0xa1, 0xa1]), 3);
        assert_eq!(mblen(SJIS, &[0xb1]), 1);
        assert_eq!(mblen(GB18030, &[0x81, 0x30, 0x81, 0x30]), 4);
    }
}
