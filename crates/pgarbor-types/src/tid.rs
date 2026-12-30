//! `tid` (PostgreSQL 18 `tid.c`): a tuple identifier `(block,offset)`, block `u32`, offset `u16`.
//!
//! Held as `Datum::Int8` with the block above the 16 offset bits, so integer order is PG's order
//! (block first, then offset) and the value is never negative.
//!
//! [`from_rowid`] and [`to_rowid`] map a table's storage row id to its `ctid`. A block holds
//! [`OFFSETS_PER_BLOCK`] slots, the most a PostgreSQL heap page can (`MaxHeapTuplesPerPage` at 8 kB). A
//! page takes only the versions that fit it (`pgarbor_common::page`), so slots skip the rest of a block.
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum};
use crate::func::{FuncImpl, ScalarFn};
use crate::io;
use crate::scalar::oid_types::{hash_bytes, hash_bytes_ext};
use pgarbor_common::{PgError, Result, SqlState};

/// Rows per block of the `ctid` numbering.
pub const OFFSETS_PER_BLOCK: u64 = pgarbor_common::page::ROWS_PER_BLOCK;

fn pack(block: u32, offset: u16) -> Datum {
    Datum::Int8((i64::from(block) << 16) | i64::from(offset))
}

fn unpack(d: &Datum) -> Result<(u32, u16)> {
    match d {
        Datum::Int8(v) => match u32::try_from(*v >> 16) {
            Ok(block) => Ok((block, (*v & 0xffff) as u16)),
            Err(_) => Err(PgError::internal("tid value is out of range")),
        },
        other => Err(type_mismatch("tid", other)),
    }
}

/// The `ctid` of the row with storage id `rowid` (row ids start at 1).
pub fn from_rowid(rowid: u64) -> Result<Datum> {
    let index = rowid.checked_sub(1).ok_or_else(|| PgError::internal("row id 0 has no ctid"))?;
    let block = u32::try_from(index / OFFSETS_PER_BLOCK).map_err(|_| {
        PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, format!("row id {rowid} is beyond the last tuple identifier"))
    })?;
    Ok(pack(block, (index % OFFSETS_PER_BLOCK) as u16 + 1))
}

/// Block and offset of a `tid`.
pub fn block_and_offset(d: &Datum) -> Result<(u32, u16)> {
    unpack(d)
}

/// The storage row id behind a `ctid` made by [`from_rowid`].
pub fn rowid_text(rowid: u64) -> Result<String> {
    let (block, offset) = unpack(&from_rowid(rowid)?)?;
    Ok(format!("({block},{offset})"))
}

pub fn to_rowid(d: &Datum) -> Result<u64> {
    let (block, offset) = unpack(d)?;
    let offset = u64::from(offset);
    if offset == 0 || offset > OFFSETS_PER_BLOCK {
        return Err(PgError::internal("ctid does not name a stored row"));
    }
    Ok(u64::from(block) * OFFSETS_PER_BLOCK + offset)
}

/// How many row ids have a `ctid` less than `d`, or not greater than it if `inclusive`. `d` need not name a row.
pub fn rows_up_to(d: &Datum, inclusive: bool) -> Result<u64> {
    let (block, offset) = unpack(d)?;
    let offset = u64::from(offset);
    let below = if inclusive { offset } else { offset.saturating_sub(1) };
    Ok(u64::from(block) * OFFSETS_PER_BLOCK + below.min(OFFSETS_PER_BLOCK))
}

/// C `strtoul(s, &end, 10)` for a 64-bit `long`: the value and the rest of the string. `None` on overflow.
/// Without digits the value is 0 and nothing is consumed.
fn strtoul(s: &[u8]) -> Option<(u64, &[u8])> {
    let mut i = s.iter().take_while(|c| matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')).count();
    let negative = s.get(i) == Some(&b'-');
    if matches!(s.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    let digits = s[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return Some((0, s));
    }
    let mut value: u64 = 0;
    for c in &s[i..i + digits] {
        value = value.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    Some((if negative { value.wrapping_neg() } else { value }, &s[i + digits..]))
}

/// `tidin`. Like PG, text before the opening parenthesis and after the closing one is ignored.
pub(crate) fn input(s: &str) -> Result<Datum> {
    parse(s.as_bytes()).ok_or_else(|| io::invalid_input_syntax("tid", s))
}

fn parse(s: &[u8]) -> Option<Datum> {
    let mut starts = [0usize; 2];
    let mut found = 0;
    for (i, c) in s.iter().enumerate() {
        if found == 2 || *c == b')' {
            break;
        }
        if *c == b',' || (*c == b'(' && found == 0) {
            starts[found] = i + 1;
            found += 1;
        }
    }
    if found < 2 {
        return None;
    }
    let (block, rest) = strtoul(&s[starts[0]..])?;
    if rest.first() != Some(&b',') {
        return None;
    }
    // PG takes the block as an unsigned or a sign-extended 32-bit number.
    let low = block as u32;
    if block != u64::from(low) && block != i64::from(low as i32) as u64 {
        return None;
    }
    let (offset, rest) = strtoul(&s[starts[1]..])?;
    if rest.first() != Some(&b')') {
        return None;
    }
    Some(pack(low, u16::try_from(offset).ok()?))
}

/// `tidout`.
pub(crate) fn output(d: &Datum) -> Result<String> {
    let (block, offset) = unpack(d)?;
    Ok(format!("({block},{offset})"))
}

/// `tidrecv`: block `u32` and offset `u16`, big-endian.
pub(crate) fn recv(buf: &[u8]) -> Result<Datum> {
    let [b0, b1, b2, b3, o0, o1] = io::fixed::<6>(buf)?;
    Ok(pack(u32::from_be_bytes([b0, b1, b2, b3]), u16::from_be_bytes([o0, o1])))
}

/// `tidsend`.
pub(crate) fn send(d: &Datum) -> Result<Vec<u8>> {
    let (block, offset) = unpack(d)?;
    let mut out = block.to_be_bytes().to_vec();
    out.extend_from_slice(&offset.to_be_bytes());
    Ok(out)
}

/// The six bytes PG hashes: the block's high and low halves, then the offset, each little-endian.
pub(crate) fn hash_image(d: &Datum) -> Result<[u8; 6]> {
    let (block, offset) = unpack(d)?;
    let (hi, lo, off) = (((block >> 16) as u16).to_le_bytes(), (block as u16).to_le_bytes(), offset.to_le_bytes());
    Ok([hi[0], hi[1], lo[0], lo[1], off[0], off[1]])
}

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal("tid argument is missing"))
}

fn compare(args: &[Datum]) -> Result<std::cmp::Ordering> {
    Ok(unpack(arg(args, 0)?)?.cmp(&unpack(arg(args, 1)?)?))
}

fn hash_extended(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let seed = match arg(args, 1)? {
        Datum::Int8(seed) => *seed as u64,
        other => return Err(type_mismatch("int8", other)),
    };
    Ok(Datum::Int8(hash_bytes_ext(&hash_image(arg(args, 0)?)?, seed) as i64))
}

/// Function registry hook (`prosrc` names are PG's C functions).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "tideq" => |a, _| Ok(Datum::Bool(compare(a)?.is_eq())),
        "tidne" => |a, _| Ok(Datum::Bool(compare(a)?.is_ne())),
        "tidlt" => |a, _| Ok(Datum::Bool(compare(a)?.is_lt())),
        "tidle" => |a, _| Ok(Datum::Bool(compare(a)?.is_le())),
        "tidgt" => |a, _| Ok(Datum::Bool(compare(a)?.is_gt())),
        "tidge" => |a, _| Ok(Datum::Bool(compare(a)?.is_ge())),
        "bttidcmp" => |a, _| Ok(Datum::Int4(compare(a)? as i32)),
        "tidlarger" => |a, _| Ok(arg(a, if compare(a)?.is_ge() { 0 } else { 1 })?.clone()),
        "tidsmaller" => |a, _| Ok(arg(a, if compare(a)?.is_le() { 0 } else { 1 })?.clone()),
        "tidsend" => |a, _| Ok(Datum::Bytea(send(arg(a, 0)?)?)),
        "hashtid" => |a, _| Ok(Datum::Int4(hash_bytes(&hash_image(arg(a, 0)?)?) as i32)),
        "hashtidextended" => hash_extended,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canon(s: &str) -> Option<String> {
        output(&input(s).ok()?).ok()
    }

    #[test]
    fn input_follows_pg() {
        for (text, want) in [
            ("(0,1)", "(0,1)"),
            ("(-1,65535)", "(4294967295,65535)"),
            ("x(1,2)zz", "(1,2)"),
            (",3,4)", "(3,4)"),
            ("( 1, +2)", "(1,2)"),
        ] {
            assert_eq!(canon(text).as_deref(), Some(want), "{text}");
        }
        for text in ["", "(1,2", "(1)", "(1,65536)", "(1,-1)", "(4294967296,1)", "(-2147483649,1)", "(1 ,2)", "(a,2)"] {
            let err = input(text).expect_err(text);
            assert!(err.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION);
            assert_eq!(err.message, format!("invalid input syntax for type tid: \"{text}\""));
        }
    }

    #[test]
    fn hashes_and_wire_format_match_pg() -> Result<()> {
        // hashtid, hashtidextended(.., 5) and tidsend from PostgreSQL 18.6.
        let d = input("(70000,7)")?;
        assert_eq!(hash_bytes(&hash_image(&d)?) as i32, 628892533);
        assert_eq!(hash_bytes_ext(&hash_image(&d)?, 5) as i64, 9214758555004822802);
        assert_eq!(send(&d)?, [0, 1, 0x11, 0x70, 0, 7]);
        assert_eq!(recv(&send(&d)?)?, d);
        Ok(())
    }

    #[test]
    fn row_ids_round_trip_in_order() -> Result<()> {
        let mut last = Datum::Int8(0);
        for rowid in [1, 2, 291, 292, 582, 583, 1_000_000] {
            let d = from_rowid(rowid)?;
            assert_eq!(to_rowid(&d)?, rowid);
            assert!(unpack(&last)? < unpack(&d)?);
            last = d;
        }
        assert_eq!(output(&from_rowid(292)?)?, "(1,1)");
        assert!(from_rowid(0).is_err() && from_rowid(u64::MAX).is_err());
        Ok(())
    }
}
