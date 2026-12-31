//! `macaddr` and `macaddr8`: text parsing, formatting, helpers, and builtin dispatch (PostgreSQL
//! `mac.c`, `mac8.c`).

use crate::catalog_data::BuiltinProc;
use crate::datum::{Datum, type_mismatch};
use crate::func::ScalarFn;
use pgarbor_common::{PgError, Result, SqlState};

use super::{boolean, hash, hash_extended};

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// One `sscanf` `%x` / `%2x` conversion: leading blanks, then at most `width` characters of an
/// optional sign, an optional `0x` prefix and hex digits. The result is truncated to 32 bits.
fn scan_hex(b: &[u8], mut i: usize, width: usize) -> Option<(u64, usize)> {
    while b.get(i).is_some_and(|&c| is_space(c)) {
        i += 1;
    }
    let end = b.len().min(i.saturating_add(width));
    let field = b.get(..end)?;
    let negative = field.get(i) == Some(&b'-');
    if matches!(field.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    // A bare `0x` converts to zero, as glibc does.
    let mut matched = false;
    if field.get(i) == Some(&b'0') && matches!(field.get(i + 1), Some(b'x' | b'X')) {
        i += 2;
        matched = true;
    }
    let mut value = 0u64;
    while let Some(digit) = field.get(i).and_then(|&c| (c as char).to_digit(16)) {
        value = value.saturating_mul(16).saturating_add(u64::from(digit));
        i += 1;
        matched = true;
    }
    if negative && value != u64::MAX {
        value = value.wrapping_neg();
    }
    matched.then_some((value & u64::from(u32::MAX), i))
}

/// The input layouts `macaddr_in` tries: field width and the separator before fields 2..6.
const MAC_LAYOUTS: [(usize, [&str; 5]); 7] = [
    (usize::MAX, [":", ":", ":", ":", ":"]),
    (usize::MAX, ["-", "-", "-", "-", "-"]),
    (2, ["", "", ":", "", ""]),
    (2, ["", "", "-", "", ""]),
    (2, ["", ".", "", ".", ""]),
    (2, ["", "-", "", "-", ""]),
    (2, ["", "", "", "", ""]),
];

fn scan_layout(b: &[u8], width: usize, separators: &[&str; 5]) -> Option<[u64; 6]> {
    let mut fields = [0u64; 6];
    let mut i = 0;
    for (n, field) in fields.iter_mut().enumerate() {
        if n > 0 {
            let sep = separators[n - 1].as_bytes();
            if !b[i..].starts_with(sep) {
                return None;
            }
            i += sep.len();
        }
        (*field, i) = scan_hex(b, i, width)?;
    }
    b[i..].iter().all(|&c| is_space(c)).then_some(fields)
}

pub(crate) fn parse_macaddr(s: &str) -> Result<[u8; 6]> {
    let fields = MAC_LAYOUTS
        .iter()
        .find_map(|(width, seps)| scan_layout(s.as_bytes(), *width, seps))
        .ok_or_else(|| mac_syntax("macaddr", s))?;
    let mut out = [0u8; 6];
    for (slot, field) in out.iter_mut().zip(fields) {
        *slot = u8::try_from(field).map_err(|_| {
            PgError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("invalid octet value in \"macaddr\" value: \"{s}\""),
            )
        })?;
    }
    Ok(out)
}

fn mac_syntax(type_name: &str, s: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("invalid input syntax for type {type_name}: \"{s}\""),
    )
}

fn scan_macaddr8(b: &[u8]) -> Option<[u8; 8]> {
    let mut i = 0;
    while b.get(i).is_some_and(|&c| is_space(c)) {
        i += 1;
    }
    let mut bytes = [0u8; 8];
    let mut count = 0;
    let mut spacer = None;
    while i + 1 < b.len() {
        if count == 8 {
            return None;
        }
        let high = (b[i] as char).to_digit(16)?;
        let low = (b[i + 1] as char).to_digit(16)?;
        bytes[count] = (high * 16 + low) as u8;
        count += 1;
        i += 2;
        if let Some(&c) = b.get(i).filter(|c| matches!(c, b':' | b'-' | b'.')) {
            if *spacer.get_or_insert(c) != c {
                return None;
            }
            i += 1;
        }
        if (count == 6 || count == 8) && b.get(i).is_some_and(|&c| is_space(c)) {
            while b.get(i).is_some_and(|&c| is_space(c)) {
                i += 1;
            }
            if i < b.len() {
                return None;
            }
        }
    }
    // PostgreSQL reads two characters at a time, so a single leftover character is ignored.
    match count {
        8 => Some(bytes),
        6 => Some([bytes[0], bytes[1], bytes[2], 0xff, 0xfe, bytes[3], bytes[4], bytes[5]]),
        _ => None,
    }
}

pub(crate) fn parse_macaddr8(s: &str) -> Result<[u8; 8]> {
    scan_macaddr8(s.as_bytes()).ok_or_else(|| mac_syntax("macaddr8", s))
}

pub(crate) fn mac_text(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

fn mac(d: &Datum) -> Result<&[u8; 6]> {
    match d {
        Datum::MacAddr(v) => Ok(v),
        other => Err(type_mismatch("macaddr", other)),
    }
}

fn mac8(d: &Datum) -> Result<&[u8; 8]> {
    match d {
        Datum::MacAddr8(v) => Ok(v),
        other => Err(type_mismatch("macaddr8", other)),
    }
}

fn zip<const N: usize>(a: &[u8; N], b: &[u8; N], op: impl Fn(u8, u8) -> u8) -> [u8; N] {
    std::array::from_fn(|i| op(a[i], b[i]))
}

fn truncate<const N: usize>(a: &[u8; N]) -> [u8; N] {
    std::array::from_fn(|i| if i < 3 { a[i] } else { 0 })
}

pub(super) fn lookup(proc: &BuiltinProc) -> Option<ScalarFn> {
    let f: ScalarFn = match proc.prosrc {
        "macaddr_eq" => |a, _| boolean(mac(&a[0])? == mac(&a[1])?),
        "macaddr_ne" => |a, _| boolean(mac(&a[0])? != mac(&a[1])?),
        "macaddr_lt" => |a, _| boolean(mac(&a[0])? < mac(&a[1])?),
        "macaddr_le" => |a, _| boolean(mac(&a[0])? <= mac(&a[1])?),
        "macaddr_gt" => |a, _| boolean(mac(&a[0])? > mac(&a[1])?),
        "macaddr_ge" => |a, _| boolean(mac(&a[0])? >= mac(&a[1])?),
        "macaddr_cmp" => |a, _| Ok(Datum::Int4(mac(&a[0])?.cmp(mac(&a[1])?) as i32)),
        "macaddr_not" => |a, _| Ok(Datum::MacAddr(mac(&a[0])?.map(|b| !b))),
        "macaddr_and" => |a, _| Ok(Datum::MacAddr(zip(mac(&a[0])?, mac(&a[1])?, |x, y| x & y))),
        "macaddr_or" => |a, _| Ok(Datum::MacAddr(zip(mac(&a[0])?, mac(&a[1])?, |x, y| x | y))),
        "macaddr_trunc" => |a, _| Ok(Datum::MacAddr(truncate(mac(&a[0])?))),
        "hashmacaddr" => |a, _| hash(mac(&a[0])?),
        "hashmacaddrextended" => |a, _| hash_extended(mac(&a[0])?, &a[1]),

        "macaddr8_eq" => |a, _| boolean(mac8(&a[0])? == mac8(&a[1])?),
        "macaddr8_ne" => |a, _| boolean(mac8(&a[0])? != mac8(&a[1])?),
        "macaddr8_lt" => |a, _| boolean(mac8(&a[0])? < mac8(&a[1])?),
        "macaddr8_le" => |a, _| boolean(mac8(&a[0])? <= mac8(&a[1])?),
        "macaddr8_gt" => |a, _| boolean(mac8(&a[0])? > mac8(&a[1])?),
        "macaddr8_ge" => |a, _| boolean(mac8(&a[0])? >= mac8(&a[1])?),
        "macaddr8_cmp" => |a, _| Ok(Datum::Int4(mac8(&a[0])?.cmp(mac8(&a[1])?) as i32)),
        "macaddr8_not" => |a, _| Ok(Datum::MacAddr8(mac8(&a[0])?.map(|b| !b))),
        "macaddr8_and" => |a, _| Ok(Datum::MacAddr8(zip(mac8(&a[0])?, mac8(&a[1])?, |x, y| x & y))),
        "macaddr8_or" => |a, _| Ok(Datum::MacAddr8(zip(mac8(&a[0])?, mac8(&a[1])?, |x, y| x | y))),
        "macaddr8_trunc" => |a, _| Ok(Datum::MacAddr8(truncate(mac8(&a[0])?))),
        "macaddr8_set7bit" => |a, _| {
            let mut v = *mac8(&a[0])?;
            v[0] |= 0x02;
            Ok(Datum::MacAddr8(v))
        },
        "macaddrtomacaddr8" => |a, _| {
            let m = mac(&a[0])?;
            Ok(Datum::MacAddr8([m[0], m[1], m[2], 0xff, 0xfe, m[3], m[4], m[5]]))
        },
        "macaddr8tomacaddr" => |a, _| {
            let m = mac8(&a[0])?;
            if m[3] != 0xff || m[4] != 0xfe {
                return Err(PgError::new(
                    SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                    "macaddr8 data out of range to convert to macaddr",
                )
                .with_hint(
                    "Only addresses that have FF and FE as values in the 4th and 5th bytes from the \
                     left, for example xx:xx:xx:ff:fe:xx:xx:xx, are eligible to be converted from \
                     macaddr8 to macaddr.",
                ));
            }
            Ok(Datum::MacAddr([m[0], m[1], m[2], m[5], m[6], m[7]]))
        },
        "hashmacaddr8" => |a, _| hash(mac8(&a[0])?),
        "hashmacaddr8extended" => |a, _| hash_extended(mac8(&a[0])?, &a[1]),
        _ => return None,
    };
    Some(f)
}
