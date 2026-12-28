//! PostgreSQL's conversion functions (`conv.c` and `conversion_procs/`), one character at a time: which pairs
//! of encodings have one, and what each does with the character at the start of its input.

use super::encoding::{MULE_INTERNAL, SQL_ASCII, UTF8};
use super::encoding_cjk_data as cjk;
use super::encoding_data::{DIRECT, TO_UNICODE};
use super::encoding_mb::{self, BIG5, EUC_CN, EUC_JIS_2004, EUC_JP, EUC_KR, EUC_TW, GB18030, SHIFT_JIS_2004, SJIS};
use super::encoding_mb_data::{tables, Tables};

const LATIN1: i32 = 8;
const LATIN2: i32 = 9;
const LATIN3: i32 = 10;
const LATIN4: i32 = 11;
const WIN866: i32 = 20;
const KOI8R: i32 = 22;
const WIN1251: i32 = 23;
const ISO_8859_5: i32 = 25;
const WIN1250: i32 = 29;

// The leading bytes of MULE_INTERNAL characters (`pg_wchar.h`).
const LC_ISO8859_1: u8 = 0x81;
const LC_ISO8859_2: u8 = 0x82;
const LC_ISO8859_3: u8 = 0x83;
const LC_ISO8859_4: u8 = 0x84;
const LC_JISX0201K: u8 = 0x89;
const LC_KOI8_R: u8 = 0x8b;
const LC_GB2312_80: u8 = 0x91;
const LC_JISX0208: u8 = 0x92;
const LC_KS5601: u8 = 0x93;
const LC_JISX0212: u8 = 0x94;
const LC_CNS11643_1: u8 = 0x95;
const LC_CNS11643_2: u8 = 0x96;
const LC_CNS11643_3: u8 = 0xf6;
const LC_CNS11643_4: u8 = 0xf7;
const LC_CNS11643_7: u8 = 0xfa;
const LCPRV2_B: u8 = 0x9d;

/// The codes PostgreSQL writes for a kanji that the other encoding does not have.
const EUC_ALTERNATE: u16 = 0xa2ae;
const SJIS_ALTERNATE: u16 = 0x81ac;

/// Why a conversion stopped. The slice starts with the character the error names.
pub(super) enum Stop<'a> {
    Invalid(&'a [u8]),
    Untranslatable(&'a [u8]),
}

/// Whether PostgreSQL has a conversion function from `from` to `to`.
pub(super) fn exists(from: i32, to: i32) -> bool {
    let local = |e: i32| !matches!(e, SQL_ASCII | UTF8 | MULE_INTERNAL);
    let has_mule = |e: i32| {
        matches!(e, EUC_JP | SJIS | EUC_CN | EUC_KR | EUC_TW | BIG5 | LATIN1..=LATIN4)
            || matches!(e, KOI8R | ISO_8859_5 | WIN1251 | WIN866 | WIN1250)
    };
    let between = |a: i32, b: i32| (from, to) == (a, b) || (from, to) == (b, a);
    match (from, to) {
        (UTF8, other) | (other, UTF8) => local(other),
        (MULE_INTERNAL, other) | (other, MULE_INTERNAL) => has_mule(other),
        _ => {
            between(EUC_JP, SJIS)
                || between(EUC_TW, BIG5)
                || between(EUC_JIS_2004, SHIFT_JIS_2004)
                || direct(from, to).is_some()
        }
    }
}

/// The single-byte table from `from` straight to `to`.
fn direct(from: i32, to: i32) -> Option<&'static [u8; 128]> {
    DIRECT.iter().find(|(f, t, _)| *f == from && *t == to).map(|(_, _, table)| table)
}

/// The high half of `table` for `byte`, `None` where the table has nothing.
fn high_byte(table: &[u8; 128], byte: u8) -> Option<u8> {
    let mapped = *table.get(usize::from(byte.checked_sub(0x80)?))?;
    (mapped != 0).then_some(mapped)
}

/// Converts the character at the start of `s` and returns how many bytes it had. `exists(from, to)` holds.
pub(super) fn step<'a>(from: i32, to: i32, s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let Some(&c) = s.first() else { return Err(Stop::Invalid(s)) };
    if c == 0 {
        return Err(Stop::Invalid(s));
    }
    if c < 0x80 {
        out.push(c);
        return Ok(1);
    }
    match (from, to) {
        (UTF8, _) => from_utf8(to, s, out),
        (_, UTF8) => to_utf8(from, s, out),
        (MULE_INTERNAL, _) => from_mule(to, s, out),
        (_, MULE_INTERNAL) => to_mule(from, s, out),
        (EUC_JP, SJIS) => euc_jp_to_sjis(s, out),
        (SJIS, EUC_JP) => sjis_to_euc_jp(s, out),
        (EUC_TW, BIG5) => euc_tw_to_big5(s, out),
        (BIG5, EUC_TW) => big5_to_euc_tw(s, out),
        (EUC_JIS_2004, SHIFT_JIS_2004) => euc_2004_to_sjis_2004(s, out),
        (SHIFT_JIS_2004, EUC_JIS_2004) => sjis_2004_to_euc_2004(s, out),
        _ => {
            out.push(direct(from, to).and_then(|t| high_byte(t, c)).ok_or(Stop::Untranslatable(s))?);
            Ok(1)
        }
    }
}

/// The length of the valid character of `encoding` at the start of `s` (PG `pg_encoding_verifymbchar`).
fn verified(encoding: i32, s: &[u8]) -> Result<usize, Stop<'_>> {
    encoding_mb::verifychar(encoding, s).ok_or(Stop::Invalid(s))
}

/// The UTF-8 character at the start of `s`.
fn utf8_char(s: &[u8]) -> Option<(char, usize)> {
    let length = match s.first()? {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    };
    let c = std::str::from_utf8(s.get(..length)?).ok()?.chars().next()?;
    Some((c, length))
}

fn lookup(pairs: &[(u32, u32)], key: u32) -> Option<u32> {
    let index = pairs.binary_search_by_key(&key, |&(k, _)| k).ok()?;
    Some(pairs.get(index)?.1)
}

/// Appends the bytes of a code.
fn push_code(out: &mut Vec<u8>, code: u32) {
    out.extend(code.to_be_bytes().into_iter().skip_while(|&b| b == 0));
}

fn push_point(out: &mut Vec<u8>, point: u32) -> Option<()> {
    out.extend_from_slice(char::from_u32(point)?.encode_utf8(&mut [0; 4]).as_bytes());
    Some(())
}

/// PG `UtfToLocal`, `utf8_to_iso8859_1`.
fn from_utf8<'a>(to: i32, s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let (c, length) = utf8_char(s).ok_or(Stop::Invalid(s))?;
    let point = u32::from(c);
    let untranslatable = Stop::Untranslatable(s);
    if let Some(table) = TO_UNICODE.iter().find(|(e, _)| *e == to).map(|(_, t)| t) {
        let at = table.iter().position(|&u| u != 0 && u32::from(u) == point);
        out.push(at.and_then(|i| u8::try_from(i + 0x80).ok()).ok_or(untranslatable)?);
        return Ok(length);
    }
    let Some(found) = tables(to) else { return Err(untranslatable) };
    if let Some(taken) = combined_from_utf8(found, point, s, length, out)? {
        return Ok(taken);
    }
    let code = lookup(&found.from_unicode, point).or_else(|| (to == GB18030).then(|| gb18030_code(point))?);
    push_code(out, code.ok_or(untranslatable)?);
    Ok(length)
}

/// Two characters that have one code in `found`: the bytes taken, if `s` starts with such a pair.
fn combined_from_utf8<'a>(
    found: &Tables,
    first: u32,
    s: &'a [u8],
    length: usize,
    out: &mut Vec<u8>,
) -> Result<Option<usize>, Stop<'a>> {
    let rest = s.get(length..).unwrap_or_default();
    if found.from_pairs.is_empty() || rest.is_empty() {
        return Ok(None);
    }
    // PostgreSQL looks at the next character whatever the first one is, and a bad one stops it here.
    let announced = encoding_mb::utf8_length(rest);
    if rest.len() < announced {
        return Err(Stop::Invalid(s.get(..length.min(rest.len())).unwrap_or(s)));
    }
    if rest.first() == Some(&0) {
        return Ok(None);
    }
    let (second, size) = utf8_char(rest).ok_or(Stop::Invalid(rest))?;
    let key = (first, u32::from(second));
    let Ok(index) = found.from_pairs.binary_search_by_key(&key, |&(a, b, _)| (a, b)) else { return Ok(None) };
    let Some(&(_, _, code)) = found.from_pairs.get(index) else { return Ok(None) };
    push_code(out, code);
    Ok(Some(length + size))
}

/// PG `LocalToUtf`, `iso8859_1_to_utf8`.
fn to_utf8<'a>(from: i32, s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let untranslatable = Stop::Untranslatable(s);
    if let Some(table) = TO_UNICODE.iter().find(|(e, _)| *e == from).map(|(_, t)| t) {
        let point = s.first().and_then(|b| table.get(usize::from(b.checked_sub(0x80)?))).copied();
        push_point(out, u32::from(point.filter(|&p| p != 0).ok_or(untranslatable)?)).ok_or(Stop::Untranslatable(s))?;
        return Ok(1);
    }
    let length = verified(from, s)?;
    let code = s.iter().take(length).fold(0u32, |n, &b| (n << 8) | u32::from(b));
    let Some(found) = tables(from) else { return Err(untranslatable) };
    if let Some(point) = lookup(&found.to_unicode, code) {
        push_point(out, point).ok_or(untranslatable)?;
    } else if let Ok(index) = found.to_pairs.binary_search_by_key(&code, |&(c, _, _)| c) {
        let &(_, first, second) = found.to_pairs.get(index).ok_or(Stop::Untranslatable(s))?;
        push_point(out, first).and_then(|()| push_point(out, second)).ok_or(untranslatable)?;
    } else {
        let point = (from == GB18030).then(|| gb18030_point(code)).flatten();
        point.and_then(|p| push_point(out, p)).ok_or(untranslatable)?;
    }
    Ok(length)
}

/// The ranges of GB18030 four-byte codes that no table lists (`utf8_and_gb18030.c`): first and last code
/// point, and the code of the first.
const GB18030_RANGES: [(u32, u32, u32); 13] = [
    (0x0452, 0x200f, 0x8130_d330),
    (0x2643, 0x2e80, 0x8137_a839),
    (0x361b, 0x3917, 0x8230_a633),
    (0x3ce1, 0x4055, 0x8231_d438),
    (0x4160, 0x4336, 0x8232_c937),
    (0x44d7, 0x464b, 0x8233_a339),
    (0x478e, 0x4946, 0x8233_e838),
    (0x49b8, 0x4c76, 0x8234_a131),
    (0x9fa6, 0xd7ff, 0x8235_8f33),
    (0xe865, 0xf92b, 0x8336_d030),
    (0xfa2a, 0xfe2f, 0x8430_9c38),
    (0xffe6, 0xffff, 0x8431_a234),
    (0x1_0000, 0x10_ffff, 0x9030_8130),
];

/// The position of a four-byte GB18030 code among all of them.
fn gb_linear(code: u32) -> Option<u32> {
    let [a, b, c, d] = code.to_be_bytes().map(u32::from);
    (a * 12600 + b * 1260 + c * 10 + d).checked_sub(0x81 * 12600 + 0x30 * 1260 + 0x81 * 10 + 0x30)
}

fn gb18030_code(point: u32) -> Option<u32> {
    let &(first, _, code) = GB18030_RANGES.iter().find(|(first, last, _)| (*first..=*last).contains(&point))?;
    let linear = point - first + gb_linear(code)?;
    let bytes = [0x81 + linear / 12600, 0x30 + linear / 1260 % 10, 0x81 + linear / 10 % 126, 0x30 + linear % 10];
    Some(u32::from_be_bytes([0, 1, 2, 3].map(|i| u8::try_from(bytes[i]).unwrap_or(0))))
}

fn gb18030_point(code: u32) -> Option<u32> {
    GB18030_RANGES.iter().find_map(|&(first, last, start)| {
        // The last code of a range is as far from its first as the code points are.
        let offset = gb_linear(code)?.checked_sub(gb_linear(start)?)?;
        (code >= start && offset <= last - first).then(|| first + offset)
    })
}

/// The bytes of an ISO or Cyrillic character, behind its leading byte in MULE_INTERNAL.
fn to_mule<'a>(from: i32, s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let c = s.first().copied().unwrap_or(0);
    let second = s.get(1).copied().unwrap_or(0);
    let lead = match from {
        LATIN1 => Some((LC_ISO8859_1, LATIN1)),
        LATIN2 | WIN1250 => Some((LC_ISO8859_2, LATIN2)),
        LATIN3 => Some((LC_ISO8859_3, LATIN3)),
        LATIN4 => Some((LC_ISO8859_4, LATIN4)),
        KOI8R | ISO_8859_5 | WIN1251 | WIN866 => Some((LC_KOI8_R, KOI8R)),
        _ => None,
    };
    if let Some((lead, charset)) = lead {
        let byte = if charset == from {
            c
        } else {
            direct(from, charset).and_then(|t| high_byte(t, c)).ok_or(Stop::Untranslatable(s))?
        };
        out.extend_from_slice(&[lead, byte]);
        return Ok(1);
    }
    match from {
        EUC_JP => {
            let length = verified(from, s)?;
            match c {
                0x8e => out.extend_from_slice(&[LC_JISX0201K, second]),
                0x8f => {
                    out.push(LC_JISX0212);
                    out.extend_from_slice(s.get(1..3).ok_or(Stop::Invalid(s))?);
                }
                _ => out.extend_from_slice(&[LC_JISX0208, c, second]),
            }
            Ok(length)
        }
        SJIS => sjis_to_mule(s, out),
        // Only that both bytes are high is checked, not the range.
        EUC_CN => {
            if second < 0x80 {
                return Err(Stop::Invalid(s));
            }
            out.extend_from_slice(&[LC_GB2312_80, c, second]);
            Ok(2)
        }
        EUC_KR => {
            if verified(from, s)? != 2 {
                return Err(Stop::Invalid(s));
            }
            out.extend_from_slice(&[LC_KS5601, c, second]);
            Ok(2)
        }
        EUC_TW => {
            let length = verified(from, s)?;
            if c == 0x8e {
                match second {
                    0xa1 => out.push(LC_CNS11643_1),
                    0xa2 => out.push(LC_CNS11643_2),
                    plane => out.extend_from_slice(&[LCPRV2_B, plane.wrapping_sub(0xa3).wrapping_add(LC_CNS11643_3)]),
                }
                out.extend_from_slice(s.get(2..4).ok_or(Stop::Invalid(s))?);
            } else {
                out.extend_from_slice(&[LC_CNS11643_1, c, second]);
            }
            Ok(length)
        }
        BIG5 => {
            let length = verified(from, s)?;
            let (lead, cns) = big5_to_cns(u16::from_be_bytes([c, second])).ok_or(Stop::Untranslatable(s))?;
            if lead == LC_CNS11643_3 || lead == LC_CNS11643_4 {
                out.push(LCPRV2_B);
            }
            out.push(lead);
            out.extend_from_slice(&cns.to_be_bytes());
            Ok(length)
        }
        _ => Err(Stop::Untranslatable(s)),
    }
}

/// Converts a MULE_INTERNAL character to the encoding that has its character set.
fn from_mule<'a>(to: i32, s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let byte = |i: usize| s.get(i).copied().unwrap_or(0);
    let (c, c1, c2) = (byte(0), byte(1), byte(2));
    let untranslatable = Stop::Untranslatable(s);
    let charset = match to {
        LATIN1 => Some((LC_ISO8859_1, LATIN1)),
        LATIN2 | WIN1250 => Some((LC_ISO8859_2, LATIN2)),
        LATIN3 => Some((LC_ISO8859_3, LATIN3)),
        LATIN4 => Some((LC_ISO8859_4, LATIN4)),
        KOI8R | ISO_8859_5 | WIN1251 | WIN866 => Some((LC_KOI8_R, KOI8R)),
        _ => None,
    };
    if let Some((lead, charset)) = charset {
        let length = encoding_mb::mblen(MULE_INTERNAL, s);
        if s.len() < length {
            return Err(Stop::Invalid(s));
        }
        if length != 2 || c != lead || c1 < 0x80 {
            return Err(untranslatable);
        }
        out.push(if charset == to { c1 } else { direct(charset, to).and_then(|t| high_byte(t, c1)).ok_or(untranslatable)? });
        return Ok(2);
    }
    if to == EUC_CN {
        // PostgreSQL does not check the character set's length before the bytes of the character.
        if c != LC_GB2312_80 {
            return Err(untranslatable);
        }
        if s.len() < 3 || c1 < 0x80 || c2 < 0x80 {
            return Err(Stop::Invalid(s));
        }
        out.extend_from_slice(&[c1, c2]);
        return Ok(3);
    }
    let length = verified(MULE_INTERNAL, s)?;
    match (to, c) {
        (EUC_KR, LC_KS5601) | (EUC_JP, LC_JISX0208) | (EUC_TW, LC_CNS11643_1) => out.extend_from_slice(&[c1, c2]),
        (EUC_JP, LC_JISX0201K) => out.extend_from_slice(&[0x8e, c1]),
        (EUC_JP, LC_JISX0212) => out.extend_from_slice(&[0x8f, c1, c2]),
        (SJIS, LC_JISX0201K) => out.push(c1),
        (SJIS, LC_JISX0208) => push_sjis(out, c1, c2, 0x6f, u16::from_be_bytes([c1, c2]) >= 0xf5a1),
        (SJIS, LC_JISX0212) => jisx0212_to_sjis(out, c1, c2),
        (EUC_TW, LC_CNS11643_2) => out.extend_from_slice(&[0x8e, 0xa2, c1, c2]),
        (EUC_TW, LCPRV2_B) if (LC_CNS11643_3..=LC_CNS11643_7).contains(&c1) => {
            out.extend_from_slice(&[0x8e, c1 - LC_CNS11643_3 + 0xa3, c2, byte(3)]);
        }
        (BIG5, LC_CNS11643_1 | LC_CNS11643_2 | LCPRV2_B) => {
            let (lead, cns) = if c == LCPRV2_B { (c1, [c2, byte(3)]) } else { (c, [c1, c2]) };
            let code = cns_to_big5(u16::from_be_bytes(cns), lead).ok_or(untranslatable)?;
            out.extend_from_slice(&code.to_be_bytes());
        }
        _ => return Err(untranslatable),
    }
    Ok(length)
}

/// Writes a two-byte JIS code (in EUC form) as SJIS; `above` are the rows that lie 0x54 below their number.
fn push_sjis(out: &mut Vec<u8>, c1: u8, c2: u8, shift: u8, above: bool) {
    let row = if above { c1.wrapping_sub(0x54) } else { c1 };
    // C's arithmetic: a row below 0xa1 shifts a negative number.
    let lead = ((i32::from(row) - 0xa1) >> 1) + if row < 0xdf { 0x81 } else { 0xc1 };
    let lead = lead + if above { i32::from(shift) } else { 0 };
    out.push(lead.to_le_bytes()[0]);
    let back = if row & 1 == 0 {
        2
    } else if c2 < 0xe0 {
        0x61
    } else {
        0x60
    };
    out.push(c2.wrapping_sub(back));
}

/// The second byte of an EUC code for the second byte of an SJIS one.
fn euc_second(c2: u8) -> u8 {
    let add = if c2 > 0x9e { 2 } else { 0x60 };
    c2.wrapping_add(add).wrapping_add(u8::from(c2 < 0x80))
}

fn euc_first(c1: u8, base: u8, c2: u8) -> u8 {
    ((c1 & 0x3f) << 1).wrapping_add(base).wrapping_add(u8::from(c2 > 0x9e))
}

fn jisx0212_to_sjis(out: &mut Vec<u8>, c1: u8, c2: u8) {
    let code = u16::from_be_bytes([c1, c2]);
    if code >= 0xf5a1 {
        push_sjis(out, c1, c2, 0x74, true);
    } else {
        let kanji = cjk::IBM_KANJI.iter().find(|(_, _, euc)| euc & 0xffff == u32::from(code));
        let code = kanji.and_then(|&(_, sjis, _)| u16::try_from(sjis).ok()).unwrap_or(SJIS_ALTERNATE);
        out.extend_from_slice(&code.to_be_bytes());
    }
}

/// What a two-byte SJIS character is in the JIS character sets.
enum Jis {
    X0208(u8, u8),
    X0212(u8, u8),
}

/// PG's mapping of a two-byte SJIS character, with NEC's and IBM's extensions.
fn jis_of_sjis(c1: u8, c2: u8) -> Jis {
    let mut code = u32::from(u16::from_be_bytes([c1, c2]));
    if (0xed40..0xf040).contains(&code) {
        if let Some(&(_, sjis, _)) = cjk::IBM_KANJI.iter().find(|(nec, _, _)| *nec == code) {
            code = sjis;
        }
    }
    let [_, _, c1, c2] = code.to_be_bytes();
    let alternate = |code: u16| {
        let [a, b] = code.to_be_bytes();
        Jis::X0208(a, b)
    };
    match code {
        ..=0xeb3e => Jis::X0208(euc_first(c1, 0x9f, c2), euc_second(c2)),
        0xeb40..0xf040 | 0xfc4c..=0xfcfc => alternate(EUC_ALTERNATE),
        0xf040..0xf540 => Jis::X0208(euc_first(c1.wrapping_sub(0x6f), 0xf3, c2), euc_second(c2)),
        0xf540..0xfa40 => Jis::X0212(euc_first(c1.wrapping_sub(0x74), 0xf3, c2), euc_second(c2)),
        0xfa40.. => {
            // A code the table does not have is left as it is.
            let euc = cjk::IBM_KANJI.iter().find(|(_, sjis, _)| *sjis == code).map(|&(_, _, euc)| euc);
            let [_, _, a, b] = euc.unwrap_or(code).to_be_bytes();
            match euc {
                Some(euc) if euc >= 0x8f_0000 => Jis::X0212(a | 0x80, b | 0x80),
                Some(_) => Jis::X0208(a | 0x80, b | 0x80),
                None => Jis::X0208(c1, c2),
            }
        }
        // 0xeb3f is in none of PostgreSQL's ranges and is not a character.
        0xeb3f => Jis::X0208(c1, c2),
    }
}

/// An SJIS character that is not ASCII, checked as `sjis2mic` checks it.
fn sjis_to_mule<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let c1 = s.first().copied().unwrap_or(0);
    if (0xa1..=0xdf).contains(&c1) {
        out.extend_from_slice(&[LC_JISX0201K, c1]);
        return Ok(1);
    }
    verified(SJIS, s)?;
    match jis_of_sjis(c1, s.get(1).copied().unwrap_or(0)) {
        Jis::X0208(a, b) => out.extend_from_slice(&[LC_JISX0208, a, b]),
        Jis::X0212(a, b) => out.extend_from_slice(&[LC_JISX0212, a, b]),
    }
    Ok(2)
}

fn sjis_to_euc_jp<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let length = verified(SJIS, s)?;
    let c1 = s.first().copied().unwrap_or(0);
    if (0xa1..=0xdf).contains(&c1) {
        out.extend_from_slice(&[0x8e, c1]);
        return Ok(length);
    }
    match jis_of_sjis(c1, s.get(1).copied().unwrap_or(0)) {
        Jis::X0208(a, b) => out.extend_from_slice(&[a, b]),
        Jis::X0212(a, b) => out.extend_from_slice(&[0x8f, a, b]),
    }
    Ok(length)
}

fn euc_jp_to_sjis<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let length = verified(EUC_JP, s)?;
    let byte = |i: usize| s.get(i).copied().unwrap_or(0);
    let (c, c1, c2) = (byte(0), byte(1), byte(2));
    match c {
        0x8e => out.push(c1),
        0x8f => jisx0212_to_sjis(out, c1, c2),
        _ => push_sjis(out, c, c1, 0x6f, u16::from_be_bytes([c, c1]) >= 0xf5a1),
    }
    Ok(length)
}

/// PG `BinarySearchRange`: each entry starts a range of codes that map in sequence, 0 to nothing. The last
/// entry ends the last range.
fn search_ranges(ranges: &[(u16, u16)], code: u16) -> Option<u16> {
    // PostgreSQL's search as it is: one table is not wholly in order, and what it finds there counts.
    let (mut low, mut high) = (0, ranges.len().checked_sub(2)?);
    let (first, peer) = loop {
        if low > high {
            return None;
        }
        let mid = (low + high) / 2;
        let &(first, peer) = ranges.get(mid)?;
        if first > code {
            high = mid.checked_sub(1)?;
        } else if ranges.get(mid + 1)?.0 > code {
            break (first, peer);
        } else {
            low = mid + 1;
        }
    };
    if peer == 0 {
        return None;
    }
    let [high, low] = code.to_be_bytes().map(i32::from);
    let [first_high, first_low] = first.to_be_bytes().map(i32::from);
    let [peer_high, peer_low] = peer.to_be_bytes().map(i32::from);
    let rows = high - first_high;
    let value = if code >= 0xa140 {
        // BIG5 has 157 codes to a row, in two regions that are 0x22 apart; CNS has 94.
        let gap = match (low >= 0xa1, first_low >= 0xa1) {
            (true, false) => -0x22,
            (false, true) => 0x22,
            _ => 0,
        };
        let place = peer_low + rows * 0x9d + low - first_low + gap - 0x21;
        (peer_high << 8) + ((place / 0x5e) << 8) + 0x21 + place % 0x5e
    } else {
        let distance = rows * 0x5e + low - first_low;
        let place = peer_low + distance - if peer_low >= 0xa1 { 0x62 } else { 0x40 };
        let low = place % 0x9d;
        (peer_high << 8) + ((place / 0x9d) << 8) + if low > 0x3e { 0x62 } else { 0x40 } + low
    };
    u16::try_from(value).ok().filter(|&v| v != 0)
}

/// PG `BIG5toCNS`: the plane and the code with the high bits set.
fn big5_to_cns(big5: u16) -> Option<(u8, u16)> {
    let listed = |list: &[(u16, u16)]| list.iter().find(|(b, _)| *b == big5).map(|&(_, cns)| cns | 0x8080);
    let (plane, cns) = if big5 < 0xc940 {
        if let Some(cns) = listed(cjk::BIG5_CNS_4) {
            return Some((LC_CNS11643_4, cns));
        }
        (LC_CNS11643_1, search_ranges(cjk::BIG5_1_TO_CNS_1, big5)?)
    } else if big5 == 0xc94a {
        (LC_CNS11643_1, 0x4442)
    } else {
        if let Some(cns) = listed(cjk::BIG5_CNS_3) {
            return Some((LC_CNS11643_3, cns));
        }
        (LC_CNS11643_2, search_ranges(cjk::BIG5_2_TO_CNS_2, big5)?)
    };
    Some((plane, cns | 0x8080))
}

/// PG `CNStoBIG5`.
fn cns_to_big5(cns: u16, plane: u8) -> Option<u16> {
    let cns = cns & 0x7f7f;
    let listed = |list: &[(u16, u16)]| list.iter().find(|(_, c)| *c == cns).map(|&(big5, _)| big5);
    match plane {
        LC_CNS11643_1 => search_ranges(cjk::CNS_1_TO_BIG5_1, cns),
        LC_CNS11643_2 => search_ranges(cjk::CNS_2_TO_BIG5_2, cns),
        LC_CNS11643_3 => listed(cjk::BIG5_CNS_3),
        LC_CNS11643_4 => listed(cjk::BIG5_CNS_4),
        _ => None,
    }
}

fn euc_tw_to_big5<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let length = verified(EUC_TW, s)?;
    let byte = |i: usize| s.get(i).copied().unwrap_or(0);
    let (plane, cns) = if byte(0) == 0x8e {
        let plane = match byte(1) {
            0xa1 => LC_CNS11643_1,
            0xa2 => LC_CNS11643_2,
            other => other.wrapping_sub(0xa3).wrapping_add(LC_CNS11643_3),
        };
        (plane, [byte(2), byte(3)])
    } else {
        (LC_CNS11643_1, [byte(0), byte(1)])
    };
    let code = cns_to_big5(u16::from_be_bytes(cns), plane).ok_or(Stop::Untranslatable(s))?;
    out.extend_from_slice(&code.to_be_bytes());
    Ok(length)
}

fn big5_to_euc_tw<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let length = verified(BIG5, s)?;
    let big5 = u16::from_be_bytes([s.first().copied().unwrap_or(0), s.get(1).copied().unwrap_or(0)]);
    let (plane, cns) = big5_to_cns(big5).ok_or(Stop::Untranslatable(s))?;
    match plane {
        LC_CNS11643_1 => {}
        LC_CNS11643_2 => out.extend_from_slice(&[0x8e, 0xa2]),
        _ => out.extend_from_slice(&[0x8e, plane - LC_CNS11643_3 + 0xa3]),
    }
    out.extend_from_slice(&cns.to_be_bytes());
    Ok(length)
}

fn euc_2004_to_sjis_2004<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let length = verified(EUC_JIS_2004, s)?;
    let byte = |i: usize| i32::from(s.get(i).copied().unwrap_or(0));
    let (lead, ku, ten) = match byte(0) {
        0x8e => {
            out.push(s.get(1).copied().unwrap_or(0));
            return Ok(length);
        }
        0x8f => {
            let (ku, ten) = (byte(1) - 0xa0, byte(2) - 0xa0);
            let lead = match ku {
                1 | 3..=5 | 8 | 12..=15 => ((ku + 0x1df) >> 1) - (ku >> 3) * 3,
                78..=94 => (ku + 0x19b) >> 1,
                _ => return Err(Stop::Invalid(s)),
            };
            (lead, ku, ten)
        }
        c => {
            let (ku, ten) = (c - 0xa0, byte(1) - 0xa0);
            let lead = match ku {
                1..=62 => (ku + 0x101) >> 1,
                63..=94 => (ku + 0x181) >> 1,
                _ => return Err(Stop::Invalid(s)),
            };
            (lead, ku, ten)
        }
    };
    let trail = match (ku % 2 != 0, ten) {
        (false, _) => ten + 0x9e,
        (true, 1..=63) => ten + 0x3f,
        (true, 64..=94) => ten + 0x40,
        _ => return Err(Stop::Invalid(s)),
    };
    for value in [lead, trail] {
        out.push(u8::try_from(value).map_err(|_| Stop::Invalid(s))?);
    }
    Ok(length)
}

fn sjis_2004_to_euc_2004<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
    let length = verified(SHIFT_JIS_2004, s)?;
    let c1 = i32::from(s.first().copied().unwrap_or(0));
    if length == 1 {
        out.extend_from_slice(&[0x8e, s.first().copied().unwrap_or(0)]);
        return Ok(1);
    }
    // The column in a row pair, and 1 for the first (odd) row of the two.
    let (ten, odd) = match i32::from(s.get(1).copied().unwrap_or(0)) {
        b @ 0x40..=0x7e => (b - 0x3f, 1),
        b @ 0x80..=0x9e => (b - 0x40, 1),
        b @ 0x9f..=0xfc => (b - 0x9e, 0),
        _ => return Err(Stop::Invalid(s)),
    };
    let (second_plane, ku) = match c1 {
        0x81..=0x9f => (false, (c1 << 1) - 0x100 - odd),
        0xe0..=0xef => (false, (c1 << 1) - 0x180 - odd),
        0xf0..=0xf3 => {
            let (first, then) = match c1 {
                0xf0 => (8, 1),
                0xf1 => (4, 3),
                0xf2 => (12, 5),
                _ => (14, 13),
            };
            (true, if odd == 0 { first } else { then })
        }
        0xf4 if odd == 1 => (true, 15),
        0xf4..=0xfc => (true, (c1 << 1) - 0x19a - odd),
        _ => return Err(Stop::Invalid(s)),
    };
    if second_plane {
        out.push(0x8f);
    }
    for value in [ku + 0xa0, ten + 0xa0] {
        out.push(u8::try_from(value).map_err(|_| Stop::Invalid(s))?);
    }
    Ok(length)
}
