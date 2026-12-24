//! Multibyte conversion tables for the East Asian encodings, recorded from PostgreSQL 18.6 `convert()`.
//!
//! The tables are `encoding_mb_data.bin`, written by `gen/gen_mb_tables.py` from the output of `gen/mb_probe.sql`
//! (the format is described there). Each encoding is decoded on its first use, so a program that never converts
//! pays nothing for them.

use std::collections::BTreeMap;
use std::sync::OnceLock;

static BLOB: &[u8] = include_bytes!("encoding_mb_data.bin");

const MAGIC: &[u8] = b"PGMB";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 6;
const ENTRY_LEN: usize = 9;
/// The most encodings the blob may hold; the generator writes nine.
const MAX_TABLES: usize = 16;

/// The conversion tables of one encoding, each sorted by its first element and unique in it.
pub(super) struct Tables {
    /// Client bytes as a big-endian number, then the code point.
    pub(super) to_unicode: Vec<(u32, u32)>,
    /// Code point, then the client bytes PostgreSQL chooses for it.
    pub(super) from_unicode: Vec<(u32, u32)>,
}

static CELLS: [OnceLock<Option<Tables>>; MAX_TABLES] = [const { OnceLock::new() }; MAX_TABLES];

/// Whether the blob has tables for `encoding`.
pub(super) fn has_table(encoding: i32) -> bool {
    locate(encoding).is_some()
}

/// The tables of `encoding`, decoded on first use; `None` when there are none.
pub(super) fn tables(encoding: i32) -> Option<&'static Tables> {
    let (index, payload) = locate(encoding)?;
    CELLS.get(index)?.get_or_init(|| decode(payload)).as_ref()
}

/// The index in the directory and the payload of `encoding`.
fn locate(encoding: i32) -> Option<(usize, &'static [u8])> {
    let header = BLOB.get(..HEADER_LEN)?;
    if header.get(..MAGIC.len())? != MAGIC || *header.get(MAGIC.len())? != VERSION {
        return None;
    }
    let count = usize::from(*header.get(MAGIC.len() + 1)?);
    if count > MAX_TABLES {
        return None;
    }
    for index in 0..count {
        let start = HEADER_LEN + index * ENTRY_LEN;
        let entry = BLOB.get(start..start + ENTRY_LEN)?;
        if i32::from(*entry.first()?) == encoding {
            let offset = usize::try_from(le_u32(entry.get(1..5)?)?).ok()?;
            let len = usize::try_from(le_u32(entry.get(5..9)?)?).ok()?;
            return Some((index, BLOB.get(offset..offset.checked_add(len)?)?));
        }
    }
    None
}

fn le_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// Decodes one payload: the forward runs, the upsert runs of the inverse, then its removals.
fn decode(payload: &[u8]) -> Option<Tables> {
    let mut reader = Reader { bytes: payload, at: 0 };
    let forward = reader.runs()?;
    let upserts = reader.runs()?;
    let mut removals = Vec::new();
    let mut code = 0u64;
    for _ in 0..reader.varint()? {
        code = code.checked_add(reader.varint()?)?;
        removals.push(u32::try_from(code).ok()?);
    }
    if reader.at != payload.len() {
        return None;
    }

    let mut to_unicode = Vec::new();
    expand(&forward, &mut to_unicode)?;
    // The unicode-to-client direction is the smallest client key for each code point, then the exceptions.
    let mut inverse = BTreeMap::new();
    for &(key, code) in &to_unicode {
        inverse.entry(code).or_insert(key);
    }
    let mut changed = Vec::new();
    expand(&upserts, &mut changed)?;
    for (code, key) in changed {
        inverse.insert(code, key);
    }
    for code in removals {
        inverse.remove(&code);
    }
    Some(Tables { to_unicode, from_unicode: inverse.into_iter().collect() })
}

/// Appends the pairs of `runs` (first, second, length) in order.
fn expand(runs: &[(u32, u32, u32)], out: &mut Vec<(u32, u32)>) -> Option<()> {
    for &(first, second, length) in runs {
        for i in 0..length {
            out.push((first.checked_add(i)?, second.checked_add(i)?));
        }
    }
    Some(())
}

/// Reads the LEB128 varints of a payload.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self.bytes.get(self.at)?;
            self.at += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    /// The runs (first, second, length): each starts after the end of the previous run, and the second
    /// element is a zigzag gap.
    fn runs(&mut self) -> Option<Vec<(u32, u32, u32)>> {
        let count = self.varint()?;
        let mut out = Vec::new();
        let (mut next_first, mut next_second) = (0u64, 0i64);
        for _ in 0..count {
            let first = next_first.checked_add(self.varint()?)?;
            let second = next_second.checked_add(unzigzag(self.varint()?))?;
            let length = self.varint()?.checked_add(1)?;
            out.push((u32::try_from(first).ok()?, u32::try_from(second).ok()?, u32::try_from(length).ok()?));
            next_first = first.checked_add(length)?;
            next_second = second.checked_add(i64::try_from(length).ok()?)?;
        }
        Some(out)
    }
}

fn unzigzag(n: u64) -> i64 {
    ((n >> 1) as i64) ^ -((n & 1) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_encoding_decodes_to_sorted_unique_tables() {
        for encoding in [1, 2, 3, 4, 35, 36, 37, 38, 40] {
            let found = tables(encoding);
            assert!(found.is_some_and(|t| !t.to_unicode.is_empty() && !t.from_unicode.is_empty()));
            let Some(found) = found else { continue };
            assert!(found.to_unicode.windows(2).all(|w| w[0].0 < w[1].0));
            assert!(found.from_unicode.windows(2).all(|w| w[0].0 < w[1].0));
        }
        assert!(!has_table(5));
        assert!(tables(5).is_none());
    }

    #[test]
    fn zigzag_round_trips_signed_gaps() {
        for gap in [0i64, 1, -1, 2, -2, 1000, -1000, 1 << 40, -(1 << 40)] {
            let encoded = if gap >= 0 { (gap as u64) << 1 } else { (((-gap) as u64) << 1) - 1 };
            assert_eq!(unzigzag(encoded), gap);
        }
    }
}
