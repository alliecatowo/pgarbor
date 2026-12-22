//! `txid_snapshot` (PostgreSQL 18 `pg_snapshot`, `xid8funcs.c`): text I/O and the snapshot accessors.
//!
//! A snapshot is written `xmin:xmax:xip,xip,...`. The value is held as `Datum::Text` in canonical form
//! (the same representation `aclitem` uses), so each accessor parses it again. Input follows the pinned
//! PostgreSQL 18.6 oracle:
//! - each field is C `strtoull`-shaped: leading whitespace and a `+` are accepted, `-` is not;
//! - a value past 2^64-1 saturates at 2^64-1 (no ERANGE check), so `xmin` and `xmax` saturate;
//! - exactly 2^63 is rejected as `xmin` or `xmax` (the neighbouring values are accepted);
//! - `xmin` must be at least 1, `xmax` at least `xmin`, and every `xip` lies in `[xmin, xmax)`;
//! - `xip` values must not decrease; a repeated value is kept once; a trailing comma is accepted.
//!
//! `pg_current_snapshot()` needs the transactions in progress across sessions, so the executor implements it.
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{Datum, type_mismatch};
use crate::func::{FuncImpl, ScalarFn, SetIter};
use crate::io;
use pgarbor_common::{PgError, Result, SqlState};

/// 2^63 as an `xid8`: rejected for `xmin` and `xmax` by PG 18.6.
const REJECTED_BOUND: u64 = 1 << 63;

/// A parsed snapshot. `xip` is strictly ascending and within `[xmin, xmax)`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub xmin: u64,
    pub xmax: u64,
    pub xip: Vec<u64>,
}

fn invalid(s: &str) -> PgError {
    io::invalid_input_syntax("pg_snapshot", s)
}

/// C-locale `isspace`.
fn is_c_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// One unsigned field starting at `*pos`, read as `strtoull` does: a negative number wraps and
/// overflow saturates at `u64::MAX`. Returns `None` when no digit follows the optional sign.
fn parse_xid(b: &[u8], pos: &mut usize) -> Option<u64> {
    while b.get(*pos).is_some_and(|&c| is_c_space(c)) {
        *pos += 1;
    }
    let negative = b.get(*pos) == Some(&b'-');
    if matches!(b.get(*pos), Some(b'+' | b'-')) {
        *pos += 1;
    }
    let start = *pos;
    let mut value: u64 = 0;
    let mut overflow = false;
    while let Some(&c) = b.get(*pos).filter(|c| c.is_ascii_digit()) {
        let next = value.checked_mul(10).and_then(|v| v.checked_add(u64::from(c - b'0')));
        overflow |= next.is_none();
        value = next.unwrap_or(u64::MAX);
        *pos += 1;
    }
    if overflow {
        value = u64::MAX;
    } else if negative {
        value = value.wrapping_neg();
    }
    (*pos > start).then_some(value)
}

/// Parses the text form of a snapshot, applying PG 18.6's validation rules.
pub(crate) fn parse(s: &str) -> Result<Snapshot> {
    let b = s.as_bytes();
    let mut pos = 0;
    let xmin = parse_xid(b, &mut pos).ok_or_else(|| invalid(s))?;
    if b.get(pos) != Some(&b':') {
        return Err(invalid(s));
    }
    pos += 1;
    let xmax = parse_xid(b, &mut pos).ok_or_else(|| invalid(s))?;
    if b.get(pos) != Some(&b':') {
        return Err(invalid(s));
    }
    pos += 1;
    if xmin == 0 || xmin == REJECTED_BOUND || xmax == REJECTED_BOUND || xmax < xmin {
        return Err(invalid(s));
    }
    let mut xip: Vec<u64> = Vec::new();
    while pos < b.len() {
        let x = parse_xid(b, &mut pos).ok_or_else(|| invalid(s))?;
        if x < xmin || x >= xmax {
            return Err(invalid(s));
        }
        match xip.last() {
            Some(&last) if x < last => return Err(invalid(s)),
            Some(&last) if x == last => {}
            _ => xip.push(x),
        }
        match b.get(pos) {
            None => break,
            Some(b',') => pos += 1,
            Some(_) => return Err(invalid(s)),
        }
    }
    Ok(Snapshot { xmin, xmax, xip })
}

/// Canonical text: `xmin:xmax:` followed by the comma-separated `xip` list.
pub(crate) fn render(snap: &Snapshot) -> String {
    let mut out = format!("{}:{}:", snap.xmin, snap.xmax);
    for (i, x) in snap.xip.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&x.to_string());
    }
    out
}

/// Text input (`txid_snapshot_in`).
pub(crate) fn input(s: &str) -> Result<Datum> {
    Ok(Datum::Text(render(&parse(s)?)))
}

/// Binary input (`pg_snapshot_recv`): the `xip` count, `xmin`, `xmax`, then the `xip` members.
/// Bytes past the last member are reported by the caller.
pub(crate) fn recv(buf: &[u8]) -> Result<Datum> {
    let bad = || PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, "invalid external pg_snapshot data");
    let short = || PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message");
    let (count, mut rest) = buf.split_first_chunk::<4>().ok_or_else(short)?;
    // PG's PG_SNAPSHOT_MAX_NXIP: what fits in one allocation.
    let count = u32::try_from(i32::from_be_bytes(*count)).ok().filter(|n| *n <= 134_217_724).ok_or_else(bad)?;
    let mut next = || {
        let (head, tail) = rest.split_first_chunk::<8>().ok_or_else(short)?;
        rest = tail;
        Ok::<u64, PgError>(u64::from_be_bytes(*head))
    };
    let (xmin, xmax) = (next()?, next()?);
    if xmin == 0 || xmin == REJECTED_BOUND || xmax == REJECTED_BOUND || xmax < xmin {
        return Err(bad());
    }
    let mut xip: Vec<u64> = Vec::new();
    let mut left = count;
    while left > 0 {
        let x = next()?;
        if x < xmin || x > xmax || xip.last().is_some_and(|&last| x < last) {
            return Err(bad());
        }
        // A repeated member is dropped, and counts one member fewer.
        if xip.last() != Some(&x) {
            xip.push(x);
        }
        left -= 1;
    }
    if !rest.is_empty() {
        return Err(io::invalid_binary(""));
    }
    Ok(Datum::Text(render(&Snapshot { xmin, xmax, xip })))
}

/// Binary output (`pg_snapshot_send`).
pub(crate) fn send(d: &Datum) -> Result<Vec<u8>> {
    let snap = snapshot_of(Some(d))?;
    let count = i32::try_from(snap.xip.len()).map_err(|_| PgError::internal("snapshot is too large"))?;
    let mut out = count.to_be_bytes().to_vec();
    for x in [snap.xmin, snap.xmax].into_iter().chain(snap.xip) {
        out.extend_from_slice(&x.to_be_bytes());
    }
    Ok(out)
}

/// Text output (`txid_snapshot_out`): the stored value is already canonical.
pub(crate) fn output(d: &Datum) -> Result<String> {
    match d {
        Datum::Text(s) => Ok(s.clone()),
        other => Err(type_mismatch("Text", other)),
    }
}

/// The snapshot in argument `d`, which is never NULL here (the procs are strict).
fn snapshot_of(d: Option<&Datum>) -> Result<Snapshot> {
    match d {
        Some(Datum::Text(s)) => parse(s),
        Some(other) => Err(type_mismatch("Text", other)),
        None => Err(PgError::internal("txid_snapshot argument is missing")),
    }
}

/// `txid_visible_in_snapshot`: below `xmin` is visible, at or above `xmax` is not, and an `xip`
/// member is not visible. The `xid8` argument arrives as `int8` and is read as its unsigned bits.
pub(crate) fn is_visible(snap: &Snapshot, xid: u64) -> bool {
    xid < snap.xmin || (xid < snap.xmax && snap.xip.binary_search(&xid).is_err())
}

fn visible(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let xid = match args.first() {
        Some(Datum::Int8(v)) => *v as u64,
        Some(other) => return Err(type_mismatch("Int8", other)),
        None => return Err(PgError::internal("txid_visible_in_snapshot xid is missing")),
    };
    Ok(Datum::Bool(is_visible(&snapshot_of(args.get(1))?, xid)))
}

fn xip(args: &[Datum], _: &FuncCtx) -> Result<SetIter> {
    let snap = snapshot_of(args.first())?;
    Ok(Box::new(snap.xip.into_iter().map(|x| -> Result<Datum> { Ok(Datum::Int8(x as i64)) })))
}

/// Function registry hook for the snapshot accessors (`prosrc` names are PG's C functions).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "pg_snapshot_xmin" => |a, _| Ok(Datum::Int8(snapshot_of(a.first())?.xmin as i64)),
        "pg_snapshot_xmax" => |a, _| Ok(Datum::Int8(snapshot_of(a.first())?.xmax as i64)),
        "pg_visible_in_snapshot" => visible,
        "pg_snapshot_xip" => return Some(FuncImpl::Set(xip)),
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canon(s: &str) -> String {
        render(&parse(s).expect("valid snapshot"))
    }

    fn rejected(s: &str) -> bool {
        parse(s).is_err()
    }

    #[test]
    fn accepts_and_canonicalises_like_pg() {
        assert_eq!(canon("12:13:"), "12:13:");
        assert_eq!(canon("12:18:14,16"), "12:18:14,16");
        assert_eq!(canon("12:16:14,14"), "12:16:14");
        assert_eq!(canon("12:16:14,"), "12:16:14");
        assert_eq!(canon("5:9:6,7,"), "5:9:6,7");
        assert_eq!(canon("+5:9:"), "5:9:");
        assert_eq!(canon(" 1:5:0004"), "1:5:4");
        assert_eq!(canon("5:9: 6"), "5:9:6");
        assert_eq!(canon("1:9223372036854775807:3"), "1:9223372036854775807:3");
        assert_eq!(canon("1:9223372036854775809:"), "1:9223372036854775809:");
        assert_eq!(canon("1:18446744073709551616:"), "1:18446744073709551615:");
        assert_eq!(canon("1:9999999999999999999:9223372036854775808"), "1:9999999999999999999:9223372036854775808");
        assert_eq!(canon("5:5:"), "5:5:");
    }

    #[test]
    fn rejects_malformed_and_out_of_range_input() {
        for bad in [
            "", "12:13", "12:13:x", "12:13:14 ", "12:13:,14", "12:13:14,,15", "5:9:6 ,7", "5:9:6,7:",
            "-1:5:", "5:9:-3", "++1:5:", "5 :9:", "0:1:", "0:0:", "5:0:", "31:12:", "1:9223372036854775808:",
            "9223372036854775808:9223372036854775808:", "1:5:9223372036854775808", "12:16:14,13", "12:14:13,14",
            "12:14:13,15", "12:14:13,13,12", "5:9:4", "5:9:9", "5:9:8,8,8,6", "1:1:1",
        ] {
            assert!(rejected(bad), "expected rejection of {bad:?}");
        }
    }

    #[test]
    fn visibility_follows_bounds_and_xip() {
        let snap = parse("12:20:13,15,18").expect("valid");
        assert!(is_visible(&snap, 11));
        assert!(is_visible(&snap, 12));
        assert!(!is_visible(&snap, 13));
        assert!(is_visible(&snap, 14));
        assert!(!is_visible(&snap, 20));
        assert!(!is_visible(&snap, u64::MAX));
    }

    #[test]
    fn output_of_stored_text_is_returned_unchanged() {
        assert_eq!(output(&input("12:18:14,16").expect("valid")).expect("text"), "12:18:14,16");
    }
}
