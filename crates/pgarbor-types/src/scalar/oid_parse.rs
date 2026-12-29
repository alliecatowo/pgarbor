//! C library `strtoul`/`strtol` emulation and OID/uint64/pg_lsn parsing helpers for `oid_types`.

use crate::io::invalid_input_syntax;
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------
// C library emulation: strtoul/strtol (glibc, LP64) and isspace in the C locale
// ---------------------------------------------------------------------------

/// C `isspace` in the "C" locale (includes `\v` and `\f`).
pub(super) fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Result of a strtoul/strtol-style scan. `end == 0` means no conversion (C `endptr == s`).
struct Scan {
    value: u64,
    end: usize,
    erange: bool,
}

/// `strtoul(s, &end, 0)` on an LP64 platform: base 0 (`0x` hex, leading `0` octal, else decimal),
/// optional sign (a minus wraps the magnitude), ERANGE when the magnitude exceeds 64 bits.
fn scan_ulong_base0(b: &[u8]) -> Scan {
    let mut i = 0;
    while i < b.len() && is_c_space(b[i]) {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    let mut base: u32 = 10;
    if i < b.len() && b[i] == b'0' {
        let hex_prefix = matches!(b.get(i + 1), Some(b'x') | Some(b'X'))
            && b.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit());
        if hex_prefix {
            base = 16;
            i += 2;
        } else {
            base = 8;
        }
    }
    let digits_start = i;
    let mut value: u64 = 0;
    let mut erange = false;
    while i < b.len() {
        let Some(d) = (b[i] as char).to_digit(base) else { break };
        match value.checked_mul(u64::from(base)).and_then(|v| v.checked_add(u64::from(d))) {
            Some(v) => value = v,
            None => erange = true,
        }
        i += 1;
    }
    if i == digits_start {
        return Scan { value: 0, end: 0, erange: false };
    }
    if erange {
        return Scan { value: u64::MAX, end: i, erange: true };
    }
    let value = if neg { value.wrapping_neg() } else { value };
    Scan { value, end: i, erange: false }
}

/// `strtol(s, &end, 10)` on an LP64 platform. Returns (value, end, erange); `end == 0` = no conversion.
pub(super) fn scan_long_base10(b: &[u8]) -> (i64, usize, bool) {
    let mut i = 0;
    while i < b.len() && is_c_space(b[i]) {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    let digits_start = i;
    let mut mag: u64 = 0;
    let mut over = false;
    while i < b.len() && b[i].is_ascii_digit() {
        let d = u64::from(b[i] - b'0');
        match mag.checked_mul(10).and_then(|v| v.checked_add(d)) {
            Some(v) => mag = v,
            None => over = true,
        }
        i += 1;
    }
    if i == digits_start {
        return (0, 0, false);
    }
    if neg {
        if over || mag > (1u64 << 63) {
            (i64::MIN, i, true)
        } else {
            ((mag as i64).wrapping_neg(), i, false)
        }
    } else if over || mag > i64::MAX as u64 {
        (i64::MAX, i, true)
    } else {
        (mag as i64, i, false)
    }
}

pub(super) fn out_of_range(s: &str, type_name: &str) -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{s}\" is out of range for type {type_name}"))
}

/// Shared head of PG `uint32in_subr` / `uint64in_subr`: no-conversion → 22P02, overflow → 22003.
/// Returns (magnitude as converted by strtoul, end offset).
fn uint_core(s: &str, type_name: &str) -> Result<(u64, usize)> {
    let sc = scan_ulong_base0(s.as_bytes());
    if sc.end == 0 {
        return Err(invalid_input_syntax(type_name, s));
    }
    if sc.erange {
        return Err(out_of_range(s, type_name));
    }
    Ok((sc.value, sc.end))
}

/// The "allow only whitespace after the number" check used when `endloc` is NULL.
fn check_trailing(s: &str, end: usize, type_name: &str) -> Result<()> {
    if s.as_bytes()[end..].iter().all(|&c| is_c_space(c)) {
        Ok(())
    } else {
        Err(invalid_input_syntax(type_name, s))
    }
}

/// Parse an unsigned 32-bit OID-style value (PG `uint32in_subr`); `type_name` for messages.
// CONTRACT
pub fn parse_oid(s: &str, type_name: &str) -> Result<u32> {
    let (cvt, end) = uint_core(s, type_name)?;
    check_trailing(s, end, type_name)?;
    narrow_u32(s, type_name, cvt)
}

/// LP64 range rule of `uint32in_subr`: the value must survive as u32 unsigned or as a sign-extended
/// int, which accepts `-1` … `-2147483648` and rejects everything else.
fn narrow_u32(s: &str, type_name: &str, cvt: u64) -> Result<u32> {
    let result = cvt as u32;
    if cvt != u64::from(result) && cvt != ((result as i32) as i64 as u64) {
        return Err(out_of_range(s, type_name));
    }
    Ok(result)
}

/// `uint32in_subr` with `endloc`: parses one token at the start of `s`, returns (value, end offset).
pub(super) fn uint32_token(s: &str, type_name: &str) -> Result<(u32, usize)> {
    let (cvt, end) = uint_core(s, type_name)?;
    Ok((narrow_u32(s, type_name, cvt)?, end))
}

/// `uint64in_subr` for a whole string.
pub(super) fn parse_uint64(s: &str, type_name: &str) -> Result<u64> {
    let (cvt, end) = uint_core(s, type_name)?;
    check_trailing(s, end, type_name)?;
    Ok(cvt)
}

/// `pg_lsn_in_internal`: `HEX/HEX`, 1..=8 hex digits per half, nothing else.
pub(super) fn parse_lsn(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let len1 = b.iter().take_while(|c| c.is_ascii_hexdigit()).count();
    if len1 == 0 || len1 > 8 || b.get(len1) != Some(&b'/') {
        return None;
    }
    let rest = &b[len1 + 1..];
    let len2 = rest.iter().take_while(|c| c.is_ascii_hexdigit()).count();
    if len2 == 0 || len2 > 8 || len2 != rest.len() {
        return None;
    }
    let hi = u32::from_str_radix(&s[..len1], 16).ok()?;
    let lo = u32::from_str_radix(&s[len1 + 1..], 16).ok()?;
    Some((u64::from(hi) << 32) | u64::from(lo))
}

pub(super) fn format_lsn(v: u64) -> String {
    format!("{:X}/{:X}", v >> 32, v & 0xFFFF_FFFF)
}
