//! Sorted bulk B+tree index construction (`ADD PRIMARY KEY` / `CREATE INDEX` fast path).
//!
//! Instead of maintaining a 200k-entry `HashMap<Vec<u8>, u64>` for duplicate checking and
//! inserting index entries into the transaction overlay in random heap order, this builder:
//! 1. Collects `(key, value, rowid, probe_len)` entries in one sequential heap pass.
//! 2. Sorts entries once in ascending bytewise key order (matching the B+tree layout).
//! 3. Detects unique duplicates in one linear scan over the sorted slice, reporting the earliest
//!    physical `rowid` in the duplicate group to match PostgreSQL 18.7 error detail wording.
//! 4. Emits entries strictly in ascending order so `WriteTxn::apply` hits the bottom-up
//!    `build_from_sorted` / right-edge subtree-splice fast path instead of row-by-row CoW inserts.

use pgarbor_common::Result;
use pgarbor_types::Datum;

use crate::analyze::sizes;
use crate::index_key;
use crate::index_maint;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

/// One prepared index entry awaiting sorting and duplicate detection.
#[derive(Clone, Debug)]
pub struct PendingEntry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub rowid: u64,
    /// Prefix length participating in uniqueness checking (`0` = non-unique or NULL key).
    pub probe_len: usize,
}

/// Summary of a sorted bulk B+tree index build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkBuildStats {
    pub entries: u64,
    pub avg_key_width: usize,
}

/// Sort `entries` strictly by `(key, rowid)` and check uniqueness in one linear pass.
///
/// When `check_unique` is `true` and duplicate non-empty `probe` prefixes exist, returns
/// `Err((first_rowid, second_rowid))` for the duplicate group whose *second* physical rowid is
/// earliest (matching PostgreSQL's physical-order duplicate error reporting).
pub fn sort_and_check_unique(
    entries: &mut [PendingEntry],
    check_unique: bool,
) -> std::result::Result<(), (u64, u64)> {
    entries.sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.rowid.cmp(&b.rowid)));
    if !check_unique || entries.len() < 2 {
        return Ok(());
    }
    let mut best_dup: Option<(u64, u64)> = None;
    let mut i = 0;
    while i < entries.len() {
        let plen = entries[i].probe_len;
        if plen == 0 || plen > entries[i].key.len() {
            i += 1;
            continue;
        }
        let probe = &entries[i].key[..plen];
        let mut j = i + 1;
        while j < entries.len()
            && entries[j].probe_len == plen
            && entries[j].key.len() >= plen
            && &entries[j].key[..plen] == probe
        {
            j += 1;
        }
        if j - i > 1 {
            // Find the earliest two physical rowids in this duplicate group.
            let mut min_rowid = entries[i].rowid;
            let mut second_rowid = entries[i + 1].rowid;
            if second_rowid < min_rowid {
                std::mem::swap(&mut min_rowid, &mut second_rowid);
            }
            for item in &entries[i + 2..j] {
                if item.rowid < min_rowid {
                    second_rowid = min_rowid;
                    min_rowid = item.rowid;
                } else if item.rowid < second_rowid {
                    second_rowid = item.rowid;
                }
            }
            if best_dup.is_none_or(|(_, best_second)| second_rowid < best_second) {
                best_dup = Some((min_rowid, second_rowid));
            }
        }
        i = j;
    }
    match best_dup {
        Some(pair) => Err(pair),
        None => Ok(()),
    }
}

/// Rewrite duplicate unique entries (only when `check_unique == false`, e.g. `CLUSTER`/`ALTER TYPE`)
/// to use rowid-suffixed keys so every row remains indexed.
pub fn disambiguate_unchecked_duplicates(entries: &mut [PendingEntry]) {
    let mut i = 0;
    while i < entries.len() {
        let plen = entries[i].probe_len;
        if plen == 0 || plen > entries[i].key.len() {
            i += 1;
            continue;
        }
        let probe = entries[i].key[..plen].to_vec();
        let mut j = i + 1;
        while j < entries.len()
            && entries[j].probe_len == plen
            && entries[j].key.len() >= plen
            && &entries[j].key[..plen] == probe.as_slice()
        {
            j += 1;
        }
        if j - i > 1 {
            // Keep the lowest physical rowid unsuffixed; suffix all later rows.
            let mut owner_pos = i;
            for k in i + 1..j {
                if entries[k].rowid < entries[owner_pos].rowid {
                    owner_pos = k;
                }
            }
            for (k, entry) in entries[i..j].iter_mut().enumerate() {
                if i + k != owner_pos {
                    entry.key = index_key::with_rowid(&probe, entry.rowid);
                }
            }
        }
        i = j;
    }
    entries.sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.rowid.cmp(&b.rowid)));
}

/// Collect, sort, validate uniqueness, and write all entries of B+tree index `idx` on `td`
/// in ascending key order.
pub fn build_sorted_btree_index(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    fresh: bool,
    check: bool,
) -> Result<BulkBuildStats> {
    let mut cursor = HeapCursor::new(td.oid);
    let mut entries: Vec<PendingEntry> = Vec::new();
    let mut ticks: u32 = 0;
    let mut width = sizes::KeyWidth::default();
    let deduplicates = index_key::deduplicates(&ex.cx.se.env, idx);

    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        let mut e = match index_key::make_entry(ex, idx, rowid, &row)? {
            Some(e) => e,
            None => continue,
        };
        e.check_size(ex, idx, rowid, &row)?;
        if deduplicates {
            index_key::mark_built(&mut e.value);
        }
        if !width.full() {
            let includes = idx
                .include
                .iter()
                .map(|k| k.column.and_then(|a| row.get(usize::try_from(a - 1).ok()?)));
            width.add(ex, idx, e.values.iter().chain(includes.map(|v| v.unwrap_or(&Datum::Null))))?;
        }
        let probe_len = e.probe.as_ref().map_or(0, Vec::len);
        entries.push(PendingEntry {
            key: e.key,
            value: e.value,
            rowid,
            probe_len,
        });
    }

    if let Err((first_rowid, _dup_rowid)) = sort_and_check_unique(&mut entries, check && idx.unique) {
        let first_row = rowstore::get_row(ex, td, first_rowid)?;
        let values = match &first_row {
            Some(row) => index_key::make_entry(ex, idx, first_rowid, row)?
                .map(|e| e.values)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        return Err(index_maint::duplicate_key(ex, td, idx, &values)?);
    }
    if !check && idx.unique {
        disambiguate_unchecked_duplicates(&mut entries);
    }

    let written = entries.len() as u64;
    for entry in entries {
        ex.tick(&mut ticks)?;
        if fresh {
            ex.txn().put_fresh(&entry.key, &entry.value)?;
        } else {
            ex.txn().put(&entry.key, &entry.value)?;
        }
    }
    Ok(BulkBuildStats {
        entries: written,
        avg_key_width: width.average(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_and_check_unique_reports_earliest_physical_rowid() {
        let mut entries = vec![
            PendingEntry { key: b"b".to_vec(), value: vec![], rowid: 1, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![], rowid: 9, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![], rowid: 3, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![], rowid: 7, probe_len: 1 },
        ];
        assert_eq!(sort_and_check_unique(&mut entries, true), Err((3, 7)));
    }

    #[test]
    fn sort_and_check_unique_orders_entries_strictly_ascending() {
        let mut entries = vec![
            PendingEntry { key: b"c".to_vec(), value: vec![3], rowid: 3, probe_len: 1 },
            PendingEntry { key: b"a".to_vec(), value: vec![1], rowid: 1, probe_len: 1 },
            PendingEntry { key: b"b".to_vec(), value: vec![2], rowid: 2, probe_len: 1 },
            PendingEntry { key: b"n1".to_vec(), value: vec![4], rowid: 4, probe_len: 0 },
            PendingEntry { key: b"n1".to_vec(), value: vec![5], rowid: 5, probe_len: 0 },
        ];
        assert_eq!(sort_and_check_unique(&mut entries, true), Ok(()));
        let keys: Vec<&[u8]> = entries.iter().map(|e| e.key.as_slice()).collect();
        assert_eq!(keys, vec![&b"a"[..], &b"b"[..], &b"c"[..], &b"n1"[..], &b"n1"[..]]);
    }

    #[test]
    fn disambiguate_keeps_lowest_rowid_unsuffixed() {
        let mut entries = vec![
            PendingEntry { key: b"dup".to_vec(), value: vec![], rowid: 5, probe_len: 3 },
            PendingEntry { key: b"dup".to_vec(), value: vec![], rowid: 2, probe_len: 3 },
        ];
        sort_and_check_unique(&mut entries, false).unwrap();
        disambiguate_unchecked_duplicates(&mut entries);
        assert_eq!(entries[0].key, b"dup".to_vec());
        assert_eq!(entries[0].rowid, 2);
        assert_eq!(entries[1].key, index_key::with_rowid(b"dup", 5));
        assert_eq!(entries[1].rowid, 5);
    }
}
