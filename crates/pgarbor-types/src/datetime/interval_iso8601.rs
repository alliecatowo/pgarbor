//! ISO 8601 interval parser (`DecodeISO8601Interval`) extracted from `interval`.
use super::*;

fn byte_at(s: &[u8], p: usize) -> u8 {
    if p < s.len() {
        s[p]
    } else {
        0
    }
}

/// C `strtod` prefix scan for the shapes ISO 8601 input can contain (no hex, no inf/nan).
/// Returns (value, end index).
fn strtod_prefix(s: &[u8], start: usize) -> Option<(f64, usize)> {
    let mut i = start;
    if byte_at(s, i) == b'-' || byte_at(s, i) == b'+' {
        i += 1;
    }
    let ds = i;
    while byte_at(s, i).is_ascii_digit() {
        i += 1;
    }
    let mut ndigits = i - ds;
    if byte_at(s, i) == b'.' {
        i += 1;
        let fs = i;
        while byte_at(s, i).is_ascii_digit() {
            i += 1;
        }
        ndigits += i - fs;
    }
    if ndigits == 0 {
        return None;
    }
    if byte_at(s, i) == b'e' || byte_at(s, i) == b'E' {
        let mut j = i + 1;
        if byte_at(s, j) == b'+' || byte_at(s, j) == b'-' {
            j += 1;
        }
        if byte_at(s, j).is_ascii_digit() {
            while byte_at(s, j).is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    let text = std::str::from_utf8(&s[start..i]).ok()?;
    let v: f64 = text.parse().ok()?;
    if v.is_infinite() {
        return None; // ERANGE
    }
    if v == 0.0 {
        // underflow (ERANGE) if any mantissa digit is nonzero
        let mantissa_end = text.find(['e', 'E']).unwrap_or(text.len());
        if text[..mantissa_end].bytes().any(|c| (b'1'..=b'9').contains(&c)) {
            return None;
        }
    }
    Some((v, i))
}

/// PG `ParseISO8601Number`: returns (ipart, fpart, end index).
fn parse_iso_number(s: &[u8], p: usize) -> DtResult<(i64, f64, usize)> {
    let c = byte_at(s, p);
    if !(c.is_ascii_digit() || c == b'-' || c == b'.') {
        return Err(DtErr::BadFormat);
    }
    if c == b'-' {
        let rest = &s[p + 1..];
        if rest.len() >= 3 && (rest[..3].eq_ignore_ascii_case(b"inf") || rest[..3].eq_ignore_ascii_case(b"nan")) {
            return Err(DtErr::FieldOverflow);
        }
    }
    let (val, end) = strtod_prefix(s, p).ok_or(DtErr::BadFormat)?;
    if val.is_nan() || !(-1.0e15..=1.0e15).contains(&val) {
        return Err(DtErr::FieldOverflow);
    }
    let ipart = if val >= 0.0 { val.floor() as i64 } else { -((-val).floor() as i64) };
    let fpart = val - ipart as f64;
    Ok((ipart, fpart, end))
}

fn iso_integer_width(s: &[u8], mut p: usize) -> usize {
    if byte_at(s, p) == b'-' {
        p += 1;
    }
    let mut n = 0;
    while byte_at(s, p + n).is_ascii_digit() {
        n += 1;
    }
    n
}

/// PG `DecodeISO8601Interval`.
pub(super) fn decode_iso8601(s: &[u8]) -> DtResult<ItmIn> {
    let mut itm = ItmIn::default();
    let ovf = DtErr::FieldOverflow;
    if s.len() < 2 || s[0] != b'P' {
        return Err(DtErr::BadFormat);
    }
    let mut p = 1usize;
    let mut datepart = true;
    let mut havefield = false;

    while p < s.len() {
        if s[p] == b'T' {
            datepart = false;
            havefield = false;
            p += 1;
            continue;
        }
        let fieldstart = p;
        let (val, fval, end) = parse_iso_number(s, p)?;
        p = end;
        let unit = byte_at(s, p);
        p += 1;

        if datepart {
            match unit {
                b'Y' => {
                    if !adjust_years(val, 1, &mut itm) || !adjust_fract_years(fval, 1, &mut itm) {
                        return Err(ovf);
                    }
                }
                b'M' => {
                    if !adjust_months(val, &mut itm) || !adjust_fract_days(fval, DAYS_PER_MONTH, &mut itm) {
                        return Err(ovf);
                    }
                }
                b'W' => {
                    if !adjust_days(val, 7, &mut itm) || !adjust_fract_days(fval, 7, &mut itm) {
                        return Err(ovf);
                    }
                }
                b'D' => {
                    if !adjust_days(val, 1, &mut itm) || !adjust_fract_micro(fval, USECS_PER_DAY, &mut itm) {
                        return Err(ovf);
                    }
                }
                b'T' | 0 | b'-' => {
                    if (unit == b'T' || unit == 0) && iso_integer_width(s, fieldstart) == 8 && !havefield {
                        if !adjust_years(val / 10000, 1, &mut itm)
                            || !adjust_months((val / 100) % 100, &mut itm)
                            || !adjust_days(val % 100, 1, &mut itm)
                            || !adjust_fract_micro(fval, USECS_PER_DAY, &mut itm)
                        {
                            return Err(ovf);
                        }
                        if unit == 0 {
                            return Ok(itm);
                        }
                        datepart = false;
                        havefield = false;
                        continue;
                    }
                    // extended alternative format
                    if havefield {
                        return Err(DtErr::BadFormat);
                    }
                    if !adjust_years(val, 1, &mut itm) || !adjust_fract_years(fval, 1, &mut itm) {
                        return Err(ovf);
                    }
                    if unit == 0 {
                        return Ok(itm);
                    }
                    if unit == b'T' {
                        datepart = false;
                        havefield = false;
                        continue;
                    }

                    let (v, f, e) = parse_iso_number(s, p)?;
                    p = e;
                    if !adjust_months(v, &mut itm) || !adjust_fract_days(f, DAYS_PER_MONTH, &mut itm) {
                        return Err(ovf);
                    }
                    if p >= s.len() {
                        return Ok(itm);
                    }
                    if s[p] == b'T' {
                        datepart = false;
                        havefield = false;
                        continue;
                    }
                    if s[p] != b'-' {
                        return Err(DtErr::BadFormat);
                    }
                    p += 1;

                    let (v, f, e) = parse_iso_number(s, p)?;
                    p = e;
                    if !adjust_days(v, 1, &mut itm) || !adjust_fract_micro(f, USECS_PER_DAY, &mut itm) {
                        return Err(ovf);
                    }
                    if p >= s.len() {
                        return Ok(itm);
                    }
                    if s[p] == b'T' {
                        datepart = false;
                        havefield = false;
                        continue;
                    }
                    return Err(DtErr::BadFormat);
                }
                _ => return Err(DtErr::BadFormat),
            }
        } else {
            match unit {
                b'H' => {
                    if !adjust_micro(val, fval, USECS_PER_HOUR, &mut itm) {
                        return Err(ovf);
                    }
                }
                b'M' => {
                    if !adjust_micro(val, fval, USECS_PER_MINUTE, &mut itm) {
                        return Err(ovf);
                    }
                }
                b'S' => {
                    if !adjust_micro(val, fval, USECS_PER_SEC, &mut itm) {
                        return Err(ovf);
                    }
                }
                0 | b':' => {
                    if unit == 0 && iso_integer_width(s, fieldstart) == 6 && !havefield {
                        if !adjust_micro(val / 10000, 0.0, USECS_PER_HOUR, &mut itm)
                            || !adjust_micro((val / 100) % 100, 0.0, USECS_PER_MINUTE, &mut itm)
                            || !adjust_micro(val % 100, 0.0, USECS_PER_SEC, &mut itm)
                            || !adjust_fract_micro(fval, 1, &mut itm)
                        {
                            return Err(ovf);
                        }
                        return Ok(itm);
                    }
                    if havefield {
                        return Err(DtErr::BadFormat);
                    }
                    if !adjust_micro(val, fval, USECS_PER_HOUR, &mut itm) {
                        return Err(ovf);
                    }
                    if unit == 0 {
                        return Ok(itm);
                    }

                    let (v, f, e) = parse_iso_number(s, p)?;
                    p = e;
                    if !adjust_micro(v, f, USECS_PER_MINUTE, &mut itm) {
                        return Err(ovf);
                    }
                    if p >= s.len() {
                        return Ok(itm);
                    }
                    if s[p] != b':' {
                        return Err(DtErr::BadFormat);
                    }
                    p += 1;

                    let (v, f, e) = parse_iso_number(s, p)?;
                    p = e;
                    if !adjust_micro(v, f, USECS_PER_SEC, &mut itm) {
                        return Err(ovf);
                    }
                    if p >= s.len() {
                        return Ok(itm);
                    }
                    return Err(DtErr::BadFormat);
                }
                _ => return Err(DtErr::BadFormat),
            }
        }
        havefield = true;
    }
    Ok(itm)
}
