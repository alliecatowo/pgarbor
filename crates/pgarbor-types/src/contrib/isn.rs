//! `isn`: EAN13, ISBN13, ISMN13, ISSN13, ISBN, ISMN, ISSN and UPC product numbering types
//! (PostgreSQL 18.7 `contrib/isn/isn.c`).
//!
//! Each value holds a `u64` laid out as `(ean13_digits << 1) | invalid_flag`, encoded as a
//! 16-digit lowercase hex string so lexicographic order matches unsigned numeric order.

use pgarbor_pgdata::isn_tables::{
    EAN13_index, EAN13_range, ISBN_index, ISBN_index_new, ISBN_range, ISBN_range_new, ISMN_index,
    ISMN_range, ISSN_index, ISSN_range, UPC_index, UPC_range,
};
use super::{arg, scalar, text, Output, Session};
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};

const MAX_EAN13: u64 = 9_999_999_999_999;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Invalid,
    Any,
    Ean13,
    Isbn,
    Ismn,
    Issn,
    Upc,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Invalid | Kind::Any => "EAN13/UPC/ISxN",
            Kind::Ean13 => "EAN13",
            Kind::Isbn => "ISBN",
            Kind::Ismn => "ISMN",
            Kind::Issn => "ISSN",
            Kind::Upc => "UPC",
        }
    }
}

fn accept_of(symbol: &str) -> Kind {
    match symbol {
        "ean13_in" => Kind::Ean13,
        "isbn13_in" | "isbn_in" => Kind::Isbn,
        "ismn13_in" | "ismn_in" => Kind::Ismn,
        "issn13_in" | "issn_in" => Kind::Issn,
        "upc_in" => Kind::Upc,
        _ => Kind::Any,
    }
}

pub fn encode(val: u64) -> String {
    format!("{val:016x}")
}

pub fn decode(stored: &str) -> Result<u64> {
    u64::from_str_radix(stored, 16).map_err(|_| PgError::internal("bad stored isn"))
}

fn invalid_syntax(accept: Kind, s: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("invalid input syntax for {} number: \"{s}\"", accept.name()),
    )
}

fn out_of_range(accept: Kind, s: &str) -> PgError {
    PgError::new(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!("value \"{s}\" is out of range for {} type", accept.name()),
    )
}

fn wrong_type(actual: Kind, accept: Kind, s: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("cannot cast {} to {} for number: \"{s}\"", actual.name(), accept.name()),
    )
}

/// PG `weight_checkdig`: mod-11 weighted check digit (0..=10, 10 printed as `'X'`).
fn weight_checkdig(bytes: &[u8], mut size: u32) -> u32 {
    let mut weight = 0u32;
    for &b in bytes {
        if size <= 1 {
            break;
        }
        if b.is_ascii_digit() {
            weight += size * u32::from(b - b'0');
            size -= 1;
        }
    }
    let w = weight % 11;
    if w != 0 { 11 - w } else { 0 }
}

/// PG `checkdig`: EAN-13 mod-10 check digit (0..=9).
fn checkdig(bytes: &[u8], mut size: u32) -> u32 {
    let mut check = 0u32;
    let mut check3 = 0u32;
    let mut pos = 0u32;
    let mut iter = bytes.iter().copied();
    let mut first = true;
    for b in &mut iter {
        if first && b == b'M' {
            check3 = 3;
            pos = 1;
            first = false;
            continue;
        }
        first = false;
        if size <= 1 {
            break;
        }
        if b.is_ascii_digit() {
            if pos % 2 == 1 {
                check3 += u32::from(b - b'0');
            } else {
                check += u32::from(b - b'0');
            }
            pos += 1;
            size -= 1;
        }
    }
    let c = (check + 3 * check3) % 10;
    if c != 0 { 10 - c } else { 0 }
}

/// PG `hyphenate`: binary-search `table` using `index` to insert hyphens into `digits`.
/// Returns `(prefix_with_trailing_hyphen, remainder)` if matched, or `None`.
fn hyphenate_prefix(
    digits: &[u8],
    table: &[(&str, &str)],
    index: &[(usize, usize); 10],
) -> Option<(Vec<u8>, usize)> {
    let first = *digits.first()?;
    if !first.is_ascii_digit() {
        return None;
    }
    let (start, count) = index[(first - b'0') as usize];
    if count == 0 {
        return None;
    }
    let mut lower = start as isize - 1;
    let mut upper = (start + count) as isize;
    let mut step = (upper - lower) / 2;
    if step == 0 {
        return None;
    }
    let mut search = (lower + step) as usize;

    loop {
        let lo = table[search].0.as_bytes();
        let hi = table[search].1.as_bytes();
        let mut i = 0; // index into digits
        let mut j = 0; // index into lo/hi
        let mut in1 = false;
        let mut in2 = false;
        let mut matched = true;
        while i < digits.len() && j < lo.len() && j < hi.len() {
            let d = digits[i];
            if (in1 || d >= lo[j]) && (in2 || d <= hi[j]) {
                if d > lo[j] {
                    in1 = true;
                }
                if d < hi[j] {
                    in2 = true;
                }
                if in1 && in2 {
                    break;
                }
                i += 1;
                j += 1;
                if j < lo.len() && j < hi.len() && !lo[j].is_ascii_digit() {
                    j += 1;
                }
            } else {
                matched = false;
                if d < lo[j] && !in1 {
                    upper = search as isize;
                } else {
                    lower = search as isize;
                }
                step = (upper - lower) / 2;
                if step == 0 {
                    return None;
                }
                search = (lower + step) as usize;
                break;
            }
        }
        if matched {
            let mut out = Vec::with_capacity(digits.len() + 4);
            let mut consumed = 0;
            for &p in table[search].0.as_bytes() {
                if consumed >= digits.len() {
                    break;
                }
                if p != b'-' {
                    out.push(digits[consumed]);
                    consumed += 1;
                } else {
                    out.push(b'-');
                }
            }
            out.push(b'-');
            return Some((out, consumed));
        }
    }
}

/// Parse an ISN text representation according to PG `string2ean`.
pub fn parse(symbol: &str, s: &str, weak: bool) -> Result<u64> {
    let accept = accept_of(symbol);
    let mut buf = [b' '; 16];
    let mut pos = 3usize;
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    let mut kind = Kind::Invalid;
    let mut length = 0usize;
    let mut magic = false;
    let mut valid = true;

    while idx < bytes.len() && length <= 13 {
        let ch = bytes[idx];
        let next = bytes.get(idx + 1).copied().unwrap_or(0);
        let last = next == b'!' || next == 0;
        let is_digit = ch.is_ascii_digit();
        let (digit, ch_eff) = if ch == b'?' && last {
            magic = true;
            (true, ch)
        } else {
            (is_digit, ch)
        };

        if length == 0 && (ch_eff == b'M' || ch_eff == b'm') {
            if kind != Kind::Invalid {
                return Err(invalid_syntax(accept, s));
            }
            kind = Kind::Ismn;
            buf[pos] = b'M';
            pos += 1;
            length += 1;
        } else if length == 7 && (digit || ch_eff == b'X' || ch_eff == b'x') && last {
            if kind != Kind::Invalid {
                return Err(invalid_syntax(accept, s));
            }
            kind = Kind::Issn;
            buf[pos] = ch_eff.to_ascii_uppercase();
            pos += 1;
            length += 1;
        } else if length == 9 && (digit || ch_eff == b'X' || ch_eff == b'x') && last {
            if kind != Kind::Invalid && kind != Kind::Ismn {
                return Err(invalid_syntax(accept, s));
            }
            if kind == Kind::Invalid {
                kind = Kind::Isbn;
            }
            buf[pos] = ch_eff.to_ascii_uppercase();
            pos += 1;
            length += 1;
        } else if length == 11 && digit && last {
            if kind != Kind::Invalid {
                return Err(invalid_syntax(accept, s));
            }
            kind = Kind::Upc;
            buf[pos] = ch_eff;
            pos += 1;
            length += 1;
        } else if ch_eff == b'-' || ch_eff == b' ' {
            // Ignored separator.
        } else if ch_eff == b'!' && next == 0 {
            if !magic {
                valid = false;
            }
            magic = true;
        } else if !digit {
            return Err(invalid_syntax(accept, s));
        } else {
            if pos >= buf.len() {
                return Err(out_of_range(accept, s));
            }
            buf[pos] = ch_eff;
            pos += 1;
            length += 1;
            if length > 13 {
                return Err(out_of_range(accept, s));
            }
        }
        idx += 1;
    }

    let check: u32 = match length {
        13 => {
            if kind != Kind::Invalid {
                return Err(invalid_syntax(accept, s));
            }
            kind = Kind::Ean13;
            u32::from(buf[15].wrapping_sub(b'0'))
        }
        12 => {
            if kind != Kind::Upc {
                return Err(invalid_syntax(accept, s));
            }
            u32::from(buf[14].wrapping_sub(b'0'))
        }
        10 => {
            if kind != Kind::Isbn && kind != Kind::Ismn {
                return Err(invalid_syntax(accept, s));
            }
            if buf[12] == b'X' { 10 } else { u32::from(buf[12].wrapping_sub(b'0')) }
        }
        8 => {
            if kind != Kind::Invalid && kind != Kind::Issn {
                return Err(invalid_syntax(accept, s));
            }
            kind = Kind::Issn;
            if buf[10] == b'X' { 10 } else { u32::from(buf[10].wrapping_sub(b'0')) }
        }
        _ => return Err(invalid_syntax(accept, s)),
    };

    if accept == Kind::Ean13 && kind != Kind::Ean13 {
        return Err(wrong_type(kind, accept, s));
    }
    if accept != Kind::Any && kind != Kind::Ean13 && kind != accept {
        return Err(wrong_type(kind, accept, s));
    }

    let mut rcheck: Option<u32> = None;
    match kind {
        Kind::Ean13 => {
            let rc = checkdig(&buf[3..16], 13);
            rcheck = Some(rc);
            valid = valid && (rc == check || magic);
            let sub = if buf[3] == b'0' {
                Kind::Upc
            } else if &buf[3..6] == b"977" {
                Kind::Issn
            } else if &buf[3..6] == b"978" {
                Kind::Isbn
            } else if &buf[3..7] == b"9790" {
                Kind::Ismn
            } else if &buf[3..6] == b"979" {
                Kind::Isbn
            } else {
                Kind::Ean13
            };
            if accept != Kind::Ean13 && accept != Kind::Any && sub != accept {
                return Err(wrong_type(sub, accept, s));
            }
        }
        Kind::Ismn => {
            buf[0..4].copy_from_slice(b"9790");
            let rc = checkdig(&buf[0..13], 13);
            rcheck = Some(rc);
            valid = valid && (rc == check || magic);
        }
        Kind::Isbn => {
            buf[0..3].copy_from_slice(b"978");
            let rc = weight_checkdig(&buf[3..13], 10);
            rcheck = Some(rc);
            valid = valid && (rc == check || magic);
        }
        Kind::Issn => {
            buf[10..12].copy_from_slice(b"00");
            buf[0..3].copy_from_slice(b"977");
            let rc = weight_checkdig(&buf[3..11], 8);
            rcheck = Some(rc);
            valid = valid && (rc == check || magic);
        }
        Kind::Upc => {
            buf[2] = b'0';
            let rc = checkdig(&buf[2..15], 13);
            rcheck = Some(rc);
            valid = valid && (rc == check || magic);
        }
        _ => {}
    }

    let start = buf.iter().position(|&b| b > b' ').unwrap_or(0);
    let mut digits = [b'0'; 13];
    for (i, slot) in digits.iter_mut().enumerate().take(12) {
        if let Some(&b) = buf.get(start + i) {
            *slot = b;
        }
    }
    digits[12] = checkdig(&digits, 13) as u8 + b'0';

    let mut num = 0u64;
    for &d in &digits {
        if d.is_ascii_digit() {
            num = num * 10 + u64::from(d - b'0');
        }
    }
    let encoded = (num << 1) | u64::from(!valid);

    if !valid && !magic {
        if weak {
            return Ok((num << 1) | 1);
        }
        return Err(match rcheck {
            None => PgError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!("invalid {} number: \"{s}\"", accept.name()),
            ),
            Some(rc) => {
                let ch = if rc == 10 { 'X' } else { char::from(b'0' + rc as u8) };
                PgError::new(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    format!("invalid check digit for {} number: \"{s}\", should be {ch}", accept.name()),
                )
            }
        });
    }
    Ok(encoded)
}

/// Format an encoded `isn` value (`ean2string`).
pub fn format(val: u64, short_type: bool) -> Result<String> {
    let invalid = (val & 1) != 0;
    let num = val >> 1;
    if num > MAX_EAN13 {
        return Err(PgError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("value \"{num}\" is out of range for EAN13/UPC/ISxN type"),
        ));
    }
    let raw = format!("{num:013}");
    let digits = raw.as_bytes(); // 13 ASCII digits
    let body = &digits[..12];
    let check = digits[12];

    let (mut formatted, kind) = if let Some((mut p1, used1)) = hyphenate_prefix(body, EAN13_range, &EAN13_index) {
        let rest = &body[used1..];
        type PrefixRange<'a> = (Kind, Option<&'a [(&'a str, &'a str)]>, Option<&'a [(usize, usize); 10]>);
        let (k, table, index): PrefixRange<'_> =
            if p1.starts_with(b"978-") {
                (Kind::Isbn, Some(ISBN_range), Some(&ISBN_index))
            } else if p1.starts_with(b"977-") {
                (Kind::Issn, Some(ISSN_range), Some(&ISSN_index))
            } else if p1.starts_with(b"979-") && rest.starts_with(b"0") {
                (Kind::Ismn, Some(ISMN_range), Some(&ISMN_index))
            } else if p1.starts_with(b"979-") {
                (Kind::Isbn, Some(ISBN_range_new), Some(&ISBN_index_new))
            } else if p1.starts_with(b"0") {
                (Kind::Upc, Some(UPC_range), Some(&UPC_index))
            } else {
                (Kind::Ean13, None, None)
            };
        if let (Some(tbl), Some(idx)) = (table, index) {
            if let Some((p2, used2)) = hyphenate_prefix(rest, tbl, idx) {
                p1.extend_from_slice(&p2);
                p1.extend_from_slice(&rest[used2..]);
            } else {
                p1.extend_from_slice(rest);
            }
        } else {
            p1.extend_from_slice(rest);
        }
        p1.push(b'-');
        p1.push(check);
        (p1, k)
    } else {
        let mut out = body.to_vec();
        out.push(b'-');
        out.push(check);
        (out, Kind::Invalid)
    };

    if short_type {
        match kind {
            Kind::Isbn if formatted.starts_with(b"978-") => {
                let mut short = formatted[4..].to_vec();
                let rc = weight_checkdig(&short, 10);
                if let Some(last) = short.iter_mut().rev().find(|b| b.is_ascii_digit()) {
                    *last = if rc == 10 { b'X' } else { b'0' + rc as u8 };
                }
                formatted = short;
            }
            Kind::Ismn if formatted.len() > 4 => {
                let mut short = formatted[4..].to_vec();
                short[0] = b'M';
                formatted = short;
            }
            Kind::Issn if formatted.len() >= 12 => {
                let mut short = formatted[4..12].to_vec();
                let rc = weight_checkdig(&short, 8);
                short.push(if rc == 10 { b'X' } else { b'0' + rc as u8 });
                formatted = short;
            }
            Kind::Upc => {
                let mut short: Vec<u8> = formatted.iter().skip(1).copied().filter(u8::is_ascii_digit).collect();
                short.truncate(12);
                formatted = short;
            }
            _ => {}
        }
    }

    if invalid {
        formatted.push(b'!');
    }
    String::from_utf8(formatted).map_err(|_| PgError::internal("non-utf8 isn output"))
}

pub fn format_for_input(input_symbol: &str, stored: &str) -> Result<String> {
    let val = decode(stored)?;
    let short = matches!(input_symbol, "isbn_in" | "ismn_in" | "issn_in" | "upc_in" | "isn_in");
    format(val, short)
}

fn cast_from_ean13(stored: &str, accept: Kind) -> Result<String> {
    let val = decode(stored)?;
    let num = val >> 1;
    if num > MAX_EAN13 {
        return Err(PgError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("value \"{num}\" is out of range for {} type", accept.name()),
        ));
    }
    let raw = format!("{num:013}");
    let b = raw.as_bytes();
    let actual = if &b[..3] == b"978" {
        Kind::Isbn
    } else if &b[..3] == b"977" {
        Kind::Issn
    } else if &b[..4] == b"9790" {
        Kind::Ismn
    } else if &b[..3] == b"979" {
        Kind::Isbn
    } else if b[0] == b'0' {
        Kind::Upc
    } else {
        Kind::Ean13
    };
    if accept != Kind::Any && accept != Kind::Ean13 && accept != actual {
        let msg = if actual != Kind::Ean13 {
            format!("cannot cast EAN13({}) to {} for number: \"{raw}\"", actual.name(), accept.name())
        } else {
            format!("cannot cast {} to {} for number: \"{raw}\"", actual.name(), accept.name())
        };
        return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, msg));
    }
    Ok(encode(val))
}

fn hash_u64(v: u64) -> i32 {
    // PG hashint8 mixing.
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    let mut x = lo ^ hi;
    x = x.wrapping_add(0x9e37_79b9);
    x ^= x >> 16;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^= x >> 13;
    x = x.wrapping_mul(0xc2b2_ae35);
    x ^= x >> 16;
    x as i32
}

pub(super) fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        "isbn_cast_from_ean13" => scalar(Datum::Text(cast_from_ean13(text(args, 0)?, Kind::Isbn)?)),
        "ismn_cast_from_ean13" => scalar(Datum::Text(cast_from_ean13(text(args, 0)?, Kind::Ismn)?)),
        "issn_cast_from_ean13" => scalar(Datum::Text(cast_from_ean13(text(args, 0)?, Kind::Issn)?)),
        "upc_cast_from_ean13" => scalar(Datum::Text(cast_from_ean13(text(args, 0)?, Kind::Upc)?)),
        "is_valid" => scalar(Datum::Bool((decode(text(args, 0)?)? & 1) == 0)),
        "make_valid" => scalar(Datum::Text(encode(decode(text(args, 0)?)? & !1))),
        "accept_weak_input" => {
            let new_val = match arg(args, 0)? {
                Datum::Bool(b) => *b,
                _ => return Err(PgError::internal("isn_weak argument is not boolean")),
            };
            (session.set_setting)("isn.weak", if new_val { "on" } else { "off" })?;
            scalar(Datum::Bool(new_val))
        }
        "weak_input_status" => {
            let on = (session.setting)("isn.weak").is_some_and(|v| v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"));
            scalar(Datum::Bool(on))
        }
        "isn_lt" => scalar(Datum::Bool(decode(text(args, 0)?)? < decode(text(args, 1)?)?)),
        "isn_le" => scalar(Datum::Bool(decode(text(args, 0)?)? <= decode(text(args, 1)?)?)),
        "isn_eq" => scalar(Datum::Bool(decode(text(args, 0)?)? == decode(text(args, 1)?)?)),
        "isn_ge" => scalar(Datum::Bool(decode(text(args, 0)?)? >= decode(text(args, 1)?)?)),
        "isn_gt" => scalar(Datum::Bool(decode(text(args, 0)?)? > decode(text(args, 1)?)?)),
        "isn_ne" => scalar(Datum::Bool(decode(text(args, 0)?)? != decode(text(args, 1)?)?)),
        "isn_cmp" => scalar(Datum::Int4(decode(text(args, 0)?)?.cmp(&decode(text(args, 1)?)?) as i32)),
        "isn_hash" => scalar(Datum::Int4(hash_u64(decode(text(args, 0)?)?))),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_errors() {
        let isbn13 = parse("isbn13_in", "978-0-393-04002-9", false).unwrap();
        assert_eq!(format(isbn13, false).unwrap(), "978-0-393-04002-9");
        assert_eq!(format(isbn13, true).unwrap(), "0-393-04002-X");

        let isbn10 = parse("isbn_in", "0-901690-54-6", false).unwrap();
        assert_eq!(format(isbn10, false).unwrap(), "978-0-901690-54-8");
        assert_eq!(format(isbn10, true).unwrap(), "0-901690-54-6");

        let err = parse("isbn_in", "0-901690-54-7", false).unwrap_err();
        assert_eq!(err.message, "invalid check digit for ISBN number: \"0-901690-54-7\", should be 6");

        let weak = parse("isbn_in", "0-901690-54-7", true).unwrap();
        assert_eq!(weak & 1, 1);
        assert_eq!(format(weak, true).unwrap(), "0-901690-54-6!");

        let issn = parse("issn_in", "1436-4522", false).unwrap();
        assert_eq!(format(issn, true).unwrap(), "1436-4522");
        assert_eq!(format(issn, false).unwrap(), "977-1436-452-00-8");

        let ismn = parse("ismn_in", "M-2306-7118-7", false).unwrap();
        assert_eq!(format(ismn, true).unwrap(), "M-2306-7118-7");
        assert_eq!(format(ismn, false).unwrap(), "979-0-2306-7118-7");

        let upc = parse("upc_in", "012345678905", false).unwrap();
        assert_eq!(format(upc, true).unwrap(), "012345678905");
        assert_eq!(format(upc, false).unwrap(), "001-234567890-5");

        // Legacy `isn_out` symbol synthesizes `isn_in` and must format in short form, not raw hex.
        assert_eq!(format_for_input("isn_in", &encode(isbn10)).unwrap(), "0-901690-54-6");
        assert_eq!(format_for_input("isbn_in", &encode(isbn10)).unwrap(), "0-901690-54-6");
        assert_eq!(format_for_input("isbn13_in", &encode(isbn13)).unwrap(), "978-0-393-04002-9");
    }
}
