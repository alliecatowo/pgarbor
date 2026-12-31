//! CJK encoding-to-encoding conversions (SJIS/JIS/EUC-JP, BIG5/CNS/EUC-TW, and 2004 variants).

use super::super::encoding_cjk_data as cjk;
use super::super::encoding_mb::{BIG5, EUC_JIS_2004, EUC_JP, EUC_TW, SHIFT_JIS_2004, SJIS};
use super::{
    verified, Stop, EUC_ALTERNATE, LC_CNS11643_1, LC_CNS11643_2, LC_CNS11643_3, LC_CNS11643_4,
    LC_JISX0201K, LC_JISX0208, LC_JISX0212, SJIS_ALTERNATE,
};

/// Writes a two-byte JIS code (in EUC form) as SJIS; `above` are the rows that lie 0x54 below their number.
pub(super) fn push_sjis(out: &mut Vec<u8>, c1: u8, c2: u8, shift: u8, above: bool) {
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

pub(super) fn jisx0212_to_sjis(out: &mut Vec<u8>, c1: u8, c2: u8) {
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
    if (0xed40..0xf040).contains(&code)
        && let Some(&(_, sjis, _)) = cjk::IBM_KANJI.iter().find(|(nec, _, _)| *nec == code) {
            code = sjis;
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
pub(super) fn sjis_to_mule<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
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

pub(super) fn sjis_to_euc_jp<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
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

pub(super) fn euc_jp_to_sjis<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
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
        let mid = low.midpoint(high);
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
pub(super) fn big5_to_cns(big5: u16) -> Option<(u8, u16)> {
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
pub(super) fn cns_to_big5(cns: u16, plane: u8) -> Option<u16> {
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

pub(super) fn euc_tw_to_big5<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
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

pub(super) fn big5_to_euc_tw<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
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

pub(super) fn euc_2004_to_sjis_2004<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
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

pub(super) fn sjis_2004_to_euc_2004<'a>(s: &'a [u8], out: &mut Vec<u8>) -> Result<usize, Stop<'a>> {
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
