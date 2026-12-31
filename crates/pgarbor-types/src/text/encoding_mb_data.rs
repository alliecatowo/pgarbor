//! The conversion tables of the multibyte encodings, from PostgreSQL's map files.
//!
//! The tables are `encoding_mb_data.bin`, written by `gen/gen_mb_tables.py` (which describes the layout). Each
//! encoding is decoded on its first use, so a program that never converts pays nothing for them.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use pgarbor_pgdata::encoding_mb_data::BLOB;

const MAGIC: &[u8] = b"PGMB\x02";
const ENTRY_LEN: usize = 5;
/// One past the highest encoding number.
const ENCODINGS: usize = 42;

/// The conversion tables of one encoding, each sorted by what is looked up and unique in it.
pub(super) struct Tables {
    /// (code, code point)
    pub(super) to_unicode: Vec<(u32, u32)>,
    /// (code point, code)
    pub(super) from_unicode: Vec<(u32, u32)>,
    /// (code, code point, code point): codes that stand for two characters.
    pub(super) to_pairs: Vec<(u32, u32, u32)>,
    /// (code point, code point, code): two characters that have one code.
    pub(super) from_pairs: Vec<(u32, u32, u32)>,
}

static CELLS: [OnceLock<Option<Tables>>; ENCODINGS] = [const { OnceLock::new() }; ENCODINGS];

/// The tables of `encoding`, decoded on first use; `None` when there are none.
pub(super) fn tables(encoding: i32) -> Option<&'static Tables> {
    let index = usize::try_from(encoding).ok()?;
    CELLS.get(index)?.get_or_init(|| decode(payload(encoding)?)).as_ref()
}

/// The part of the blob that belongs to `encoding`.
fn payload(encoding: i32) -> Option<&'static [u8]> {
    let mut reader = Reader(BLOB.strip_prefix(MAGIC)?);
    let count = usize::from(reader.take::<1>()?[0]);
    let directory = reader.0.get(..count * ENTRY_LEN)?;
    let mut at = count * ENTRY_LEN;
    for entry in directory.chunks_exact(ENTRY_LEN) {
        let length = usize::try_from(Reader(entry.get(1..)?).u32()?).ok()?;
        let end = at.checked_add(length)?;
        if i32::from(*entry.first()?) == encoding {
            return reader.0.get(at..end);
        }
        at = end;
    }
    None
}

/// Reads little-endian numbers off the front of a slice.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }

    fn list<T>(&mut self, item: impl Fn(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let count = self.u32()? as usize;
        std::iter::repeat_with(|| item(self)).take(count).collect()
    }
}

fn decode(payload: &[u8]) -> Option<Tables> {
    let mut reader = Reader(payload);
    let mut to_unicode = Vec::new();
    for _ in 0..reader.u32()? {
        let first = reader.u32()?;
        for i in 0..reader.u16()? {
            let point = reader.u16()?;
            if point != 0 {
                to_unicode.push((first.checked_add(u32::from(i))?, u32::from(point)));
            }
        }
    }
    to_unicode.extend(reader.list(|r| Some((r.u32()?, r.u32()?)))?);
    to_unicode.sort_unstable();
    let dropped = reader.list(Reader::u32)?;
    let changed = reader.list(|r| Some((r.u32()?, r.u32()?)))?;
    let triple = |r: &mut Reader| Some((r.u32()?, r.u32()?, r.u32()?));
    let to_pairs = reader.list(triple)?;
    let from_pairs = reader.list(triple)?;
    if !reader.0.is_empty() {
        return None;
    }
    // From Unicode: the lowest code of each code point, then what PostgreSQL's map says otherwise.
    let mut inverse = BTreeMap::new();
    for &(code, point) in &to_unicode {
        inverse.entry(point).or_insert(code);
    }
    for point in dropped {
        inverse.remove(&point);
    }
    inverse.extend(changed);
    Some(Tables { to_unicode, from_unicode: inverse.into_iter().collect(), to_pairs, from_pairs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_encoding_decodes_to_sorted_unique_tables() {
        for encoding in [1, 2, 3, 4, 5, 35, 36, 37, 38, 39, 40, 41] {
            let found = tables(encoding);
            assert!(found.is_some_and(|t| !t.to_unicode.is_empty() && !t.from_unicode.is_empty()), "{encoding}");
            let Some(found) = found else { continue };
            assert!(found.to_unicode.windows(2).all(|w| w[0].0 < w[1].0));
            assert!(found.from_unicode.windows(2).all(|w| w[0].0 < w[1].0));
            assert_eq!(found.to_pairs.len(), found.from_pairs.len());
        }
        assert!(tables(6).is_none() && tables(-1).is_none() && tables(99).is_none());
    }
}
