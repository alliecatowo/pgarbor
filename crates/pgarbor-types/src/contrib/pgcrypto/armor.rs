//! `armor`, `dearmor` and `pgp_armor_headers` (`pgp-armor.c`, `pgp-pgsql.c`).

use super::{failed, invalid, Output};
use crate::array::Array;
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn corrupt() -> PgError {
    failed("Corrupt ascii-armor")
}

fn crc24(data: &[u8]) -> u32 {
    let mut crc: u32 = 0x00b7_04ce;
    for &b in data {
        crc ^= u32::from(b) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x100_0000 != 0 {
                crc ^= 0x0186_4cfb;
            }
        }
    }
    crc & 0x00ff_ffff
}

/// The header keys and values of the three-argument `armor` (`parse_key_value_arrays`).
pub(super) fn headers(keys: &Array, values: &Array) -> Result<Vec<(String, String)>> {
    let subscripts = |message: &str| PgError::new(SqlState(*b"2202E"), message.to_string());
    let dimensions = keys.dims.len();
    if dimensions > 1 || dimensions != values.dims.len() {
        return Err(subscripts("wrong number of array subscripts"));
    }
    if dimensions == 0 {
        return Ok(Vec::new());
    }
    if keys.items.len() != values.items.len() {
        return Err(subscripts("mismatched array dimensions"));
    }
    let read = |value: &Datum, what: &str| -> Result<String> {
        let Some(s) = value.as_str() else {
            return Err(PgError::new(SqlState(*b"22004"), format!("null value not allowed for header {what}")));
        };
        if !s.is_ascii() {
            return Err(invalid(format!("header {what} must not contain non-ASCII characters")));
        }
        if what == "key" && s.contains(": ") {
            return Err(invalid("header key must not contain \": \""));
        }
        if s.contains('\n') {
            return Err(invalid(format!("header {what} must not contain newlines")));
        }
        Ok(s.to_string())
    };
    keys.items.iter().zip(&values.items).map(|(k, v)| Ok((read(k, "key")?, read(v, "value")?))).collect()
}

pub(super) fn encode(data: &[u8], headers: &[(String, String)]) -> Vec<u8> {
    let mut out = b"-----BEGIN PGP MESSAGE-----\n".to_vec();
    for (key, value) in headers {
        out.extend_from_slice(format!("{key}: {value}\n").as_bytes());
    }
    out.push(b'\n');
    // Lines of 76 characters.
    for line in data.chunks(57) {
        base64(&mut out, line);
        out.push(b'\n');
    }
    out.push(b'=');
    base64(&mut out, &crc24(data).to_be_bytes()[1..]);
    out.extend_from_slice(b"\n-----END PGP MESSAGE-----\n");
    out
}

fn base64(out: &mut Vec<u8>, data: &[u8]) {
    for group in data.chunks(3) {
        let mut word = [0u8; 4];
        word[1..1 + group.len()].copy_from_slice(group);
        let word = u32::from_be_bytes(word);
        for i in 0..4 {
            out.push(if i <= group.len() { BASE64[((word >> (18 - 6 * i)) & 63) as usize] } else { b'=' });
        }
    }
}

/// `pg_base64_decode` of the armor, which skips white space.
fn unbase64(data: &[u8]) -> Result<Vec<u8>> {
    let (mut word, mut count, mut end) = (0u32, 0, 0);
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let mut finished = false;
    for &c in data {
        if matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
            continue;
        }
        if finished {
            return Err(corrupt());
        }
        let digit = match c {
            b'=' => {
                if end == 0 {
                    end = match count {
                        2 => 1,
                        3 => 2,
                        _ => return Err(corrupt()),
                    };
                } else if end != 1 || count != 3 {
                    return Err(corrupt());
                }
                0
            }
            c => {
                if end != 0 {
                    return Err(corrupt());
                }
                BASE64.iter().position(|&d| d == c).ok_or_else(corrupt)? as u32
            }
        };
        word = (word << 6) | digit;
        count += 1;
        if count == 4 {
            out.push((word >> 16) as u8);
            if end == 0 || end > 1 {
                out.push((word >> 8) as u8);
            }
            if end == 0 || end > 2 {
                out.push(word as u8);
            }
            if end != 0 {
                finished = true;
            }
            (word, count) = (0, 0);
        }
    }
    if count != 0 {
        return Err(corrupt());
    }
    Ok(out)
}

/// The position after the next `-----BEGIN ...-----` (or END) line from `from`, and where it starts.
fn find_line(data: &[u8], from: usize, separator: &[u8]) -> Result<(usize, usize)> {
    let mut at = from;
    let start = loop {
        let found = data[at..].windows(separator.len()).position(|w| w == separator).ok_or_else(corrupt)?;
        let found = at + found;
        if found == from || data[found - 1] == b'\n' {
            break found;
        }
        at = found + separator.len();
    };
    let mut p = start + separator.len();
    while p < data.len() && data[p] != b'-' {
        if data[p] < b' ' {
            return Err(corrupt());
        }
        p += 1;
    }
    if !data[p..].starts_with(b"-----") {
        return Err(corrupt());
    }
    p += 5;
    if p < data.len() {
        if data[p] != b'\n' && data[p] != b'\r' {
            return Err(corrupt());
        }
        if data[p] == b'\r' {
            p += 1;
        }
        if data.get(p) == Some(&b'\n') {
            p += 1;
        }
    }
    Ok((start, p))
}

/// Where the headers of an armored message are and where its base64 and the END line begin.
fn parts(data: &[u8]) -> Result<(usize, usize, usize)> {
    let (_, begin) = find_line(data, 0, b"-----BEGIN")?;
    let (end, _) = find_line(data, begin, b"-----END")?;
    // The headers end with an empty line.
    let mut p = begin;
    while p < end && data[p] != b'\n' && data[p] != b'\r' {
        p += data[p..end].iter().position(|&b| b == b'\n').ok_or_else(corrupt)? + 1;
    }
    Ok((begin, p, end))
}

pub(super) fn decode(data: &[u8]) -> Result<Vec<u8>> {
    let (_, body, end) = parts(data)?;
    let check = data[body..=end.min(data.len() - 1)].iter().rposition(|&b| b == b'=').ok_or_else(corrupt)? + body;
    let crc = unbase64(data.get(check + 1..check + 5).ok_or_else(corrupt)?)?;
    let [a, b, c] = crc[..] else { return Err(corrupt()) };
    // The character before the `=` is not part of the text.
    let out = unbase64(&data[body..check.saturating_sub(1).max(body)])?;
    if crc24(&out) != u32::from_be_bytes([0, a, b, c]) {
        return Err(corrupt());
    }
    Ok(out)
}

pub(super) fn header_rows(data: &[u8]) -> Result<Output> {
    let (begin, body, _) = parts(data)?;
    let mut rows = Vec::new();
    for line in data[begin..body].split_inclusive(|&b| b == b'\n') {
        let Some(line) = line.strip_suffix(b"\n") else { break };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let colon = line.windows(2).position(|w| w == b": ").ok_or_else(corrupt)?;
        let value = |part: &[u8]| {
            let part = crate::text::io::verify_utf8(part)?;
            Ok::<_, PgError>(Datum::Text(part.to_string()))
        };
        rows.push((value(&line[..colon])?, value(&line[colon + 2..])?));
    }
    Ok(Output::Set(rows.into_iter().map(|(k, v)| Datum::record(vec![k, v])).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbase64_rejects_data_after_padding() {
        assert_eq!(unbase64(b"Zg==").unwrap(), b"f");
        assert_eq!(unbase64(b"Zm8=").unwrap(), b"fo");
        assert_eq!(unbase64(b"Zg== \n").unwrap(), b"f");
        assert!(unbase64(b"Zg=A").is_err());
        assert!(unbase64(b"Zg==Zm9v").is_err());
        assert!(unbase64(b"Zg===").is_err());
        assert!(unbase64(b"=AAA").is_err());
        assert!(unbase64(b"A=AA").is_err());
    }
}
