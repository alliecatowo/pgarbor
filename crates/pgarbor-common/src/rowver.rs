//! Version header of a stored heap row (amendment `pgarbor-common-row-versions`): who inserted the
//! version, with which command, and the version's position (`ctid`).
//!
//! ```text
//! row value := header tuple            -- tuple = the encoding of pgarbor-types `tuple`
//! header    := 0xA8|flags varint(xmin) [flag 1: varint(cid)] [flag 2: varint(xmax)]
//!              [flag 4: varint(zigzag(slot - rowid))]
//! ```
//! `varint` is unsigned LEB128. Values written before row versions have no header: they start with a
//! tuple format byte (0x01, 0x02), which no header byte equals. [`RowHeader::frozen`] describes them.
use crate::error::{PgError, Result};

/// PG `FrozenTransactionId`: the inserter of a row that is older than every transaction id in use.
pub const FROZEN_XID: u64 = 2;

const MARKER: u8 = 0xA8;
const FLAG_CID: u8 = 1;
const FLAG_XMAX: u8 = 2;
const FLAG_SLOT: u8 = 4;
const FLAGS: u8 = 7;

/// The header of one row version.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowHeader {
    /// Transaction (or subtransaction) that wrote the version.
    pub xmin: u64,
    /// Command of `xmin` that wrote it.
    pub cid: u32,
    /// Transaction that held a lock on the row when this version replaced the locked one; 0 = none.
    pub xmax: u64,
    /// Position of the version, numbered from 1 in the order versions were written. Not the row id:
    /// an UPDATE keeps the row id and gives the new version a new slot.
    pub slot: u64,
}

impl RowHeader {
    /// Header of a row stored without one: inserted before every transaction id in use, never moved.
    pub fn frozen(rowid: u64) -> RowHeader {
        RowHeader { xmin: FROZEN_XID, cid: 0, xmax: 0, slot: rowid }
    }

    /// Append the encoded header; the tuple bytes follow it.
    pub fn encode(&self, rowid: u64, out: &mut Vec<u8>) {
        let mut flags = 0;
        for (flag, present) in [(FLAG_CID, self.cid != 0), (FLAG_XMAX, self.xmax != 0), (FLAG_SLOT, self.slot != rowid)] {
            if present {
                flags |= flag;
            }
        }
        out.push(MARKER | flags);
        put_varint(out, self.xmin);
        if flags & FLAG_CID != 0 {
            put_varint(out, u64::from(self.cid));
        }
        if flags & FLAG_XMAX != 0 {
            put_varint(out, self.xmax);
        }
        if flags & FLAG_SLOT != 0 {
            let moved = self.slot.wrapping_sub(rowid) as i64;
            put_varint(out, ((moved << 1) ^ (moved >> 63)) as u64);
        }
    }

    /// Header and tuple bytes of the stored value of row `rowid`.
    pub fn split(rowid: u64, value: &[u8]) -> Result<(RowHeader, &[u8])> {
        let Some((flags, mut rest)) = marker(value) else { return Ok((RowHeader::frozen(rowid), value)) };
        let mut header = RowHeader { xmin: take_varint(&mut rest)?, cid: 0, xmax: 0, slot: rowid };
        if flags & FLAG_CID != 0 {
            header.cid = u32::try_from(take_varint(&mut rest)?).map_err(|_| bad())?;
        }
        if flags & FLAG_XMAX != 0 {
            header.xmax = take_varint(&mut rest)?;
        }
        if flags & FLAG_SLOT != 0 {
            let z = take_varint(&mut rest)?;
            header.slot = rowid.wrapping_add((z >> 1) ^ (z & 1).wrapping_neg());
        }
        Ok((header, rest))
    }

    /// The tuple bytes of a stored value: what the row holds, whoever wrote it.
    pub fn content(value: &[u8]) -> Result<&[u8]> {
        RowHeader::split(0, value).map(|(_, tuple)| tuple)
    }
}

/// Longest header [`RowHeader::encode`] writes.
pub const MAX_HEADER: u64 = 1 + 10 + 5 + 10 + 10;

/// Start of the keys of the tables' slot counters: branch metadata (key space 3), `"slots:"`.
const SLOT_COUNTER: &[u8] = b"\0\0\0\x03slots:";

/// Key of the counter that numbers the row versions (`RowHeader::slot`) of table `relid`.
pub fn slot_counter_key(relid: u32) -> Vec<u8> {
    let mut key = SLOT_COUNTER.to_vec();
    key.extend_from_slice(&relid.to_be_bytes());
    key
}

/// True for a key of [`slot_counter_key`].
pub fn is_slot_counter_key(key: &[u8]) -> bool {
    key.starts_with(SLOT_COUNTER)
}

fn marker(value: &[u8]) -> Option<(u8, &[u8])> {
    let (first, rest) = value.split_first()?;
    (first & !FLAGS == MARKER).then_some((first & FLAGS, rest))
}

fn bad() -> PgError {
    PgError::corruption("invalid row version header")
}

/// Append `v` in groups of 7 bits, the lowest first.
pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Read what [`put_varint`] wrote and move `rest` behind it.
pub fn take_varint(rest: &mut &[u8]) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, tail) = rest.split_first().ok_or_else(bad)?;
        *rest = tail;
        let bits = u64::from(byte & 0x7f);
        if shift == 63 && bits > 1 {
            break;
        }
        v |= bits << shift;
        if byte & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_round_trip() -> Result<()> {
        for (rowid, h) in [
            (7, RowHeader { xmin: 3, cid: 0, xmax: 0, slot: 7 }),
            (7, RowHeader { xmin: u64::MAX, cid: u32::MAX, xmax: 900, slot: 8 }),
            (900, RowHeader { xmin: 1 << 33, cid: 5, xmax: 0, slot: 1 }),
            (u64::MAX, RowHeader { xmin: 3, cid: 0, xmax: 1, slot: 1 }),
        ] {
            let mut stored = Vec::new();
            h.encode(rowid, &mut stored);
            stored.extend_from_slice(&[1, 0]);
            assert_eq!(RowHeader::split(rowid, &stored)?, (h, &[1u8, 0][..]));
            assert_eq!(RowHeader::content(&stored)?, &[1, 0]);
        }
        Ok(())
    }

    #[test]
    fn a_fresh_row_costs_the_marker_and_its_xid() {
        let mut stored = Vec::new();
        RowHeader { xmin: 100, cid: 0, xmax: 0, slot: 41 }.encode(41, &mut stored);
        assert_eq!(stored, [0xA8, 100]);
    }

    #[test]
    fn values_without_a_header_are_frozen_rows() -> Result<()> {
        for old in [&[1u8, 1, 0][..], &[2, 0]] {
            assert_eq!(RowHeader::split(9, old)?, (RowHeader::frozen(9), old));
        }
        Ok(())
    }

    #[test]
    fn a_damaged_header_is_an_error() {
        for bytes in [&[0xA8u8][..], &[0xA9, 3], &[0xAC, 3, 0x80], &[0xA8, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]] {
            assert!(RowHeader::split(1, bytes).is_err(), "{bytes:?}");
        }
    }
}
