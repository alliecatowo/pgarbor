//! Version header of a stored heap row (amendment `pgarbor-common-row-versions`): who inserted the
//! version, with which command, and the version's position (`ctid`).
//!
//! ```text
//! row value := header tuple            -- tuple = the encoding of pgarbor-types `tuple`
//! header    := 0xA8|flags varint(xmin) [flag 1: varint(cid)] [flag 2: varint(xmax)]
//!              [flag 4: varint(zigzag(slot - rowid))] [flag 0x40: varint(zigzag(root - slot))]
//! flag 0x10 := the row is out of place ([`RowHeader::moved`])
//! ```
//! `varint` is unsigned LEB128. Values written before row versions have no header: they start with a
//! tuple format byte (0x01, 0x02), which no header byte equals. [`RowHeader::frozen`] describes them.
use crate::error::{PgError, Result};
use std::ops::Range;

/// PG `FrozenTransactionId`: the inserter of a row that is older than every transaction id in use.
pub const FROZEN_XID: u64 = 2;

const MARKER: u8 = 0xA8;
const FLAG_CID: u8 = 1;
const FLAG_XMAX: u8 = 2;
const FLAG_SLOT: u8 = 4;
const FLAG_MOVED: u8 = 0x10;
const FLAG_ROOT: u8 = 0x40;
const FLAGS: u8 = FLAG_CID | FLAG_XMAX | FLAG_SLOT | FLAG_MOVED | FLAG_ROOT;
/// Marker of a header that ends with the [`LongValue`]s of the row.
const MARKER_VALUES: u8 = 0x88;

/// What is remembered of a value that may be stored outside its row: PostgreSQL decides that when it
/// writes the row, so later changes of the column do not matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LongValue {
    pub attnum: u16,
    /// Its `chunk_id` in the TOAST table. An UPDATE that does not change the value keeps it.
    pub id: u32,
    /// `attstorage`: `x`, `e` or `m`; `p` for a value that stays out of line whatever the size of the row
    /// (PostgreSQL keeps the pointer of an unchanged value on UPDATE), and whose storage is not kept.
    pub storage: u8,
    /// Compressed with LZ4 if at all, not with PGLZ.
    pub lz4: bool,
    /// The row was handed this value compressed, and it stays so (PostgreSQL copies the compressed
    /// bytes of an unchanged value).
    pub compressed: bool,
}

/// `p` marks a value that stays out of line though the row fits: see `LongValue::storage`.
const STORAGES: [u8; 4] = *b"xemp";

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
    /// The slot index entries of the row point at: that of the first version of a chain of heap-only
    /// updates (PG `HEAP_ONLY_TUPLE`), else the version's own.
    pub root: u64,
    /// The row is out of place: in the order of the row ids its slot does not lie between those of its
    /// neighbours. Exactly these rows have a [`position_key`].
    pub moved: bool,
}

impl RowHeader {
    /// Header of a version written now at `slot`, by command `cid` of `xmin`: a new row in its place.
    pub fn new(xmin: u64, cid: u32, slot: u64) -> RowHeader {
        RowHeader { xmin, cid, xmax: 0, slot, root: slot, moved: false }
    }

    /// Header of a row stored without one: inserted before every transaction id in use, never moved.
    pub fn frozen(rowid: u64) -> RowHeader {
        RowHeader::new(FROZEN_XID, 0, rowid)
    }

    /// Append the encoded header; the tuple bytes follow it.
    pub fn encode(&self, rowid: u64, out: &mut Vec<u8>) {
        self.encode_with(rowid, &[], out);
    }

    /// [`RowHeader::encode`] of a row with long values.
    pub fn encode_with(&self, rowid: u64, values: &[LongValue], out: &mut Vec<u8>) {
        let mut flags = 0;
        for (flag, present) in [
            (FLAG_CID, self.cid != 0),
            (FLAG_XMAX, self.xmax != 0),
            (FLAG_SLOT, self.slot != rowid),
            (FLAG_MOVED, self.moved),
            (FLAG_ROOT, self.root != self.slot),
        ] {
            if present {
                flags |= flag;
            }
        }
        out.push(if values.is_empty() { MARKER } else { MARKER_VALUES } | flags);
        put_varint(out, self.xmin);
        if flags & FLAG_CID != 0 {
            put_varint(out, u64::from(self.cid));
        }
        if flags & FLAG_XMAX != 0 {
            put_varint(out, self.xmax);
        }
        if flags & FLAG_SLOT != 0 {
            put_varint(out, zigzag(self.slot, rowid));
        }
        if flags & FLAG_ROOT != 0 {
            put_varint(out, zigzag(self.root, self.slot));
        }
        if !values.is_empty() {
            put_varint(out, values.len() as u64);
            for v in values {
                let storage = STORAGES.iter().position(|s| *s == v.storage).unwrap_or(0) as u64;
                put_varint(out, u64::from(v.attnum));
                put_varint(out, (u64::from(v.id) << 4) | (u64::from(v.compressed) << 3) | (storage << 1) | u64::from(v.lz4));
            }
        }
    }

    /// Header and tuple bytes of the stored value of row `rowid`.
    pub fn split(rowid: u64, value: &[u8]) -> Result<(RowHeader, &[u8])> {
        let (header, mut rest, long) = RowHeader::fields(rowid, value)?;
        for _ in 0..long {
            take_varint(&mut rest)?;
            take_varint(&mut rest)?;
        }
        Ok((header, rest))
    }

    /// What is remembered of the long values of a stored row; nothing for a short row, and for one
    /// written before they were remembered.
    pub fn long_values(value: &[u8]) -> Result<Vec<LongValue>> {
        let (_, mut rest, long) = RowHeader::fields(0, value)?;
        let mut values = Vec::new();
        for _ in 0..long {
            let attnum = u16::try_from(take_varint(&mut rest)?).map_err(|_| bad())?;
            let packed = take_varint(&mut rest)?;
            let id = u32::try_from(packed >> 4).map_err(|_| bad())?;
            let storage = *STORAGES.get(((packed >> 1) & 3) as usize).ok_or_else(bad)?;
            values.push(LongValue { attnum, id, storage, lz4: packed & 1 != 0, compressed: packed & 8 != 0 });
        }
        Ok(values)
    }

    /// The header without its long values, what follows, and their number.
    fn fields(rowid: u64, value: &[u8]) -> Result<(RowHeader, &[u8], u64)> {
        let Some((flags, has_values, mut rest)) = marker(value) else { return Ok((RowHeader::frozen(rowid), value, 0)) };
        let mut header = RowHeader::new(take_varint(&mut rest)?, 0, rowid);
        header.moved = flags & FLAG_MOVED != 0;
        if flags & FLAG_CID != 0 {
            header.cid = u32::try_from(take_varint(&mut rest)?).map_err(|_| bad())?;
        }
        if flags & FLAG_XMAX != 0 {
            header.xmax = take_varint(&mut rest)?;
        }
        if flags & FLAG_SLOT != 0 {
            header.slot = unzigzag(take_varint(&mut rest)?, rowid);
        }
        header.root = if flags & FLAG_ROOT != 0 { unzigzag(take_varint(&mut rest)?, header.slot) } else { header.slot };
        let long = if has_values { take_varint(&mut rest)? } else { 0 };
        Ok((header, rest, long))
    }

    /// The tuple bytes of a stored value: what the row holds, whoever wrote it.
    pub fn content(value: &[u8]) -> Result<&[u8]> {
        RowHeader::split(0, value).map(|(_, tuple)| tuple)
    }
}

/// Longest header [`RowHeader::encode_with`] writes, for the most columns a table can have.
pub const MAX_HEADER: u64 = 1 + 10 + 5 + 10 + 10 + 10 + 2 + 1600 * (2 + 6);

/// `to - from`, small numbers first whatever their sign.
fn zigzag(to: u64, from: u64) -> u64 {
    let step = to.wrapping_sub(from) as i64;
    ((step << 1) ^ (step >> 63)) as u64
}

fn unzigzag(z: u64, from: u64) -> u64 {
    from.wrapping_add((z >> 1) ^ (z & 1).wrapping_neg())
}

/// Start of the keys of the tables' slot counters: branch metadata (key space 3), `"slots:"`.
const SLOT_COUNTER: &[u8] = b"\0\0\0\x03slots:";

/// Key of the counter that numbers the row versions (`RowHeader::slot`) of table `relid`.
pub fn slot_counter_key(relid: u32) -> Vec<u8> {
    let mut key = SLOT_COUNTER.to_vec();
    key.extend_from_slice(&relid.to_be_bytes());
    key
}

/// Start of the keys that lead from a slot to its row, `"pos:"`, in the same key space.
const POSITION: &[u8] = b"\0\0\0\x03pos:";

/// Key of the free slots of table `relid`, and start of its [`position_key`]s.
pub fn positions_key(relid: u32) -> Vec<u8> {
    let mut key = POSITION.to_vec();
    key.extend_from_slice(&relid.to_be_bytes());
    key
}

/// Key of the row that is out of place ([`RowHeader::moved`]) at `slot`; the value is [`position_value`].
pub fn position_key(relid: u32, slot: u64) -> Vec<u8> {
    let mut key = positions_key(relid);
    key.extend_from_slice(&slot.to_be_bytes());
    key
}

pub fn position_value(rowid: u64) -> [u8; 8] {
    rowid.to_be_bytes()
}

/// Slot and row id of an entry under [`position_key`].
pub fn split_position(key: &[u8], value: &[u8]) -> Result<(u64, u64)> {
    let number = |bytes: &[u8]| <[u8; 8]>::try_from(bytes).map(u64::from_be_bytes).map_err(|_| bad_position());
    let slot = key.strip_prefix(POSITION).and_then(|k| k.get(4..)).ok_or_else(bad_position)?;
    Ok((number(slot)?, number(value)?))
}

/// Start of the keys of the slots that a version has left, `"gap:"`, in the same key space.
const VACATED: &[u8] = b"\0\0\0\x03gap:";

/// Key that says that no row is in place at `slot` of table `relid`, because its version there was
/// deleted or replaced, with [`vacated_value`] (empty in files of older builds), or with the end (u64 BE)
/// of a run of slots from `slot` that no version ever had.
pub fn vacated_key(relid: u32, slot: u64) -> Vec<u8> {
    let mut key = VACATED.to_vec();
    key.extend_from_slice(&relid.to_be_bytes());
    key.extend_from_slice(&slot.to_be_bytes());
    key
}

/// Value of [`vacated_key`] for a version that transaction `xid` deleted or replaced: a tag byte, which
/// tells it from the end of a run, and the id (u64 BE).
pub fn vacated_value(xid: u64) -> [u8; 9] {
    let [a, b, c, d, e, f, g, h] = xid.to_be_bytes();
    [b'x', a, b, c, d, e, f, g, h]
}

/// The transaction of a [`vacated_value`], if the value names one.
pub fn vacated_by(value: &[u8]) -> Option<u64> {
    value.strip_prefix(b"x").and_then(|id| <[u8; 8]>::try_from(id).ok()).map(u64::from_be_bytes)
}

/// The first slot behind those a [`vacated_key`] entry names.
pub fn vacated_end(slot: u64, value: &[u8]) -> u64 {
    <[u8; 8]>::try_from(value).map_or(slot.saturating_add(1), u64::from_be_bytes)
}

/// The slot of a [`vacated_key`].
pub fn split_vacated(key: &[u8]) -> Result<u64> {
    let slot = key.strip_prefix(VACATED).and_then(|k| k.get(4..)).ok_or_else(bad_position)?;
    <[u8; 8]>::try_from(slot).map(u64::from_be_bytes).map_err(|_| bad_position())
}

/// Value of [`positions_key`]: runs of slots without a row, ascending.
pub fn encode_free_slots(runs: &[Range<u64>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut before = 0;
    for run in runs.iter().filter(|r| !r.is_empty()) {
        put_varint(&mut out, run.start.wrapping_sub(before));
        put_varint(&mut out, run.end - run.start);
        before = run.end;
    }
    out
}

pub fn decode_free_slots(mut value: &[u8]) -> Result<Vec<Range<u64>>> {
    let mut runs = Vec::new();
    let mut before = 0u64;
    while !value.is_empty() {
        let start = before.checked_add(take_varint(&mut value)?).ok_or_else(bad_position)?;
        before = start.checked_add(take_varint(&mut value)?).ok_or_else(bad_position)?;
        runs.push(start..before);
    }
    Ok(runs)
}

/// Room VACUUM found on one page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageRoom {
    pub block: u64,
    /// Free bytes, without line pointers.
    pub free: u32,
    /// The lowest line pointer above all that are in use.
    pub next: u16,
    /// Unused line pointers below `next`, ascending.
    pub holes: Vec<Range<u16>>,
}

/// Key of the [`PageRoom`]s of table `relid`. It lies between [`positions_key`] and the slot keys.
pub fn page_room_key(relid: u32) -> Vec<u8> {
    let mut key = positions_key(relid);
    key.push(0);
    key
}

/// Value of [`page_room_key`]: the first slot no version had when VACUUM looked, then the pages.
pub fn encode_page_room(end: u64, rooms: &[PageRoom]) -> Vec<u8> {
    let mut out = Vec::new();
    put_varint(&mut out, end);
    for room in rooms {
        let holes: Vec<Range<u64>> = room.holes.iter().map(|r| u64::from(r.start)..u64::from(r.end)).collect();
        let holes = encode_free_slots(&holes);
        for number in [room.block, u64::from(room.free), u64::from(room.next), holes.len() as u64] {
            put_varint(&mut out, number);
        }
        out.extend_from_slice(&holes);
    }
    out
}

pub fn decode_page_room(mut value: &[u8]) -> Result<(u64, Vec<PageRoom>)> {
    let end = take_varint(&mut value)?;
    let mut rooms = Vec::new();
    while !value.is_empty() {
        let block = take_varint(&mut value)?;
        let free = u32::try_from(take_varint(&mut value)?).map_err(|_| bad_position())?;
        let next = u16::try_from(take_varint(&mut value)?).map_err(|_| bad_position())?;
        let len = usize::try_from(take_varint(&mut value)?).map_err(|_| bad_position())?;
        let (runs, rest) = value.split_at_checked(len).ok_or_else(bad_position)?;
        value = rest;
        let narrow = |n: u64| u16::try_from(n).ok().filter(|n| *n <= 292).ok_or_else(bad_position);
        let holes = decode_free_slots(runs)?.into_iter().map(|r| Ok(narrow(r.start)?..narrow(r.end)?)).collect::<Result<_>>()?;
        rooms.push(PageRoom { block, free, next, holes });
    }
    Ok((end, rooms))
}

fn bad_position() -> PgError {
    PgError::corruption("invalid row position record")
}

/// True for the keys that number and place row versions ([`slot_counter_key`], [`positions_key`],
/// [`position_key`], [`vacated_key`]): like the headers, they are not content.
pub fn is_version_key(key: &[u8]) -> bool {
    [SLOT_COUNTER, POSITION, VACATED].iter().any(|prefix| key.starts_with(prefix))
}

/// The flags of the header, whether it has long values, and what follows the marker.
fn marker(value: &[u8]) -> Option<(u8, bool, &[u8])> {
    let (first, rest) = value.split_first()?;
    let kind = first & !FLAGS;
    (kind == MARKER || kind == MARKER_VALUES).then_some((first & FLAGS, kind == MARKER_VALUES, rest))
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
    fn long_values_follow_the_header() -> Result<()> {
        let header = RowHeader { moved: true, ..RowHeader::new(3, 1, 9) };
        let values = [
            LongValue { attnum: 2, id: 16384, storage: b'x', lz4: false, compressed: false },
            LongValue { attnum: 1600, id: u32::MAX, storage: b'm', lz4: true, compressed: true },
            LongValue { attnum: 3, id: 1, storage: b'e', lz4: false, compressed: false },
            LongValue { attnum: 4, id: 9, storage: b'p', lz4: false, compressed: false },
        ];
        let mut stored = Vec::new();
        header.encode_with(7, &values, &mut stored);
        stored.extend_from_slice(&[1, 2, 3]);
        assert_eq!(RowHeader::split(7, &stored)?, (header, &[1u8, 2, 3][..]));
        assert_eq!(RowHeader::long_values(&stored)?, values);
        // Rows of older files, with and without a header.
        assert_eq!(RowHeader::long_values(&[1, 2, 3])?, []);
        let mut plain = Vec::new();
        header.encode(7, &mut plain);
        assert_eq!(RowHeader::long_values(&plain)?, []);
        assert!(RowHeader::split(7, &stored[..stored.len() - 5]).is_err());
        Ok(())
    }

    #[test]
    fn headers_round_trip() -> Result<()> {
        for (rowid, h) in [
            (7, RowHeader::new(3, 0, 7)),
            (7, RowHeader { xmax: 900, moved: true, ..RowHeader::new(u64::MAX, u32::MAX, 8) }),
            (900, RowHeader { root: 40, ..RowHeader::new(1 << 33, 5, 1) }),
            (u64::MAX, RowHeader { xmax: 1, root: u64::MAX, moved: true, ..RowHeader::new(3, 0, 1) }),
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
        RowHeader::new(100, 0, 41).encode(41, &mut stored);
        assert_eq!(stored, [0xA8, 100]);
    }

    #[test]
    fn free_slots_round_trip() -> Result<()> {
        for runs in [&[][..], std::slice::from_ref(&(1..2)), &[3..9, 10..11, 1 << 40..u64::MAX]] {
            assert_eq!(decode_free_slots(&encode_free_slots(runs))?, runs);
        }
        assert!(decode_free_slots(&[1]).is_err());
        Ok(())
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
