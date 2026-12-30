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
#[cfg(test)]
use pgarbor_common::RowHeader;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
#[cfg(test)]
use pgarbor_types::oids;
use pgarbor_types::Datum;

use crate::analyze::sizes;
use crate::index_key;
use crate::index_maint;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

#[path = "index_build_raw.rs"]
mod index_build_raw;
#[path = "index_build_scalar.rs"]
mod index_build_scalar;

pub(crate) use index_build_raw::{
    count_heap_raw, supports_raw_heap_count, validate_not_null_raw, RawHeapSpec,
};
use index_build_scalar::try_build_scalar_int_index;
#[cfg(test)]
use index_build_raw::{extract_raw_int4, extract_raw_int8, extract_raw_oid, raw_tuple_phys_size};
#[cfg(test)]
use index_build_scalar::{check_sorted_scalar_dups, radix_sort_u64_pairs};

fn mark_expr_cols(expr: &BoundExpr, needed: &mut [bool]) {
    let _ = expr.any(&mut |node| {
        if let ExprKind::InputRef(i) = node.kind
            && let Some(slot) = needed.get_mut(i as usize)
        {
            *slot = true;
        }
        false
    });
}

/// Build a column-projection mask for `HeapCursor::next` containing only columns referenced by
/// `idx.keys`, `idx.include`, and `idx.predicate`.
fn needed_columns(td: &TableDesc, idx: &IndexDesc) -> Vec<bool> {
    let mut needed = vec![false; td.ncols()];
    for k in idx.keys.iter().chain(&idx.include) {
        if let Some(expr) = &k.expr {
            mark_expr_cols(expr, &mut needed);
        } else if let Some(attnum) = k.column {
            if let Ok(slot) = usize::try_from(attnum - 1)
                && let Some(flag) = needed.get_mut(slot)
            {
                *flag = true;
            }
        } else {
            needed.fill(true);
            return needed;
        }
    }
    if let Some(pred) = &idx.predicate {
        mark_expr_cols(pred, &mut needed);
    }
    needed
}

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

/// Detailed outcome of a sorted bulk B+tree index build, carrying optional fused NULL-check
/// flags (indexed by `track_null_attnums`) and optional raw heap `(pages, tuples)` count.
pub(crate) struct DetailedBuildResult {
    pub stats: BulkBuildStats,
    pub fused_nulls: Vec<(i16, bool)>,
    pub heap_count: Option<(u32, u64)>,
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
    Ok(build_sorted_btree_index_detailed(ex, td, idx, fresh, check, None, &[])?.stats)
}

/// [`build_sorted_btree_index`] with optional fused `(pages, tuples)` heap counting and
/// `ValidateNotNull` tracking for plain non-partial key columns listed in `track_null_attnums`.
pub(crate) fn build_sorted_btree_index_detailed(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    fresh: bool,
    check: bool,
    heap_spec: Option<RawHeapSpec>,
    track_null_attnums: &[i16],
) -> Result<DetailedBuildResult> {
    if fresh
        && let Some((stats, saw_null, heap_count)) =
            try_build_scalar_int_index(ex, td, idx, check, heap_spec.as_ref())?
    {
        let fused_nulls = match idx.keys.first().and_then(|k| k.column) {
            Some(attnum) if idx.predicate.is_none() && track_null_attnums.contains(&attnum) => {
                vec![(attnum, saw_null)]
            }
            _ => Vec::new(),
        };
        return Ok(DetailedBuildResult { stats, fused_nulls, heap_count });
    }

    let mut needed = needed_columns(td, idx);
    let fuse_targets: Vec<(i16, usize)> = if idx.predicate.is_none() {
        track_null_attnums
            .iter()
            .copied()
            .filter_map(|attnum| {
                let is_plain_key = idx.keys.iter().any(|k| k.expr.is_none() && k.column == Some(attnum));
                if !is_plain_key {
                    return None;
                }
                let slot = usize::try_from(attnum - 1).ok()?;
                let col = td.cols.get(slot)?;
                if col.generated == Some(pgarbor_catalog::model::GeneratedKind::Virtual) {
                    return None;
                }
                needed[slot] = true;
                Some((attnum, slot))
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut saw_null_flags = vec![false; fuse_targets.len()];
    let mut cursor = HeapCursor::new(td.oid);
    let mut entries: Vec<PendingEntry> = Vec::new();
    let mut ticks: u32 = 0;
    let mut width = sizes::KeyWidth::default();
    let deduplicates = index_key::deduplicates(&ex.cx.se.env, idx);

    while let Some((rowid, row)) = cursor.next(ex, td, Some(&needed))? {
        ex.tick(&mut ticks)?;
        for (flag, &(_, slot)) in saw_null_flags.iter_mut().zip(&fuse_targets) {
            if !*flag && row.get(slot).is_none_or(Datum::is_null) {
                *flag = true;
            }
        }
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
    if fresh {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = entries.into_iter().map(|e| (e.key, e.value)).collect();
        ex.txn().put_sorted_fresh(pairs)?;
    } else {
        for entry in entries {
            ex.tick(&mut ticks)?;
            ex.txn().put(&entry.key, &entry.value)?;
        }
    }
    let fused_nulls = fuse_targets
        .into_iter()
        .zip(saw_null_flags)
        .map(|((attnum, _), saw_null)| (attnum, saw_null))
        .collect();
    Ok(DetailedBuildResult {
        stats: BulkBuildStats {
            entries: written,
            avg_key_width: width.average(),
        },
        fused_nulls,
        heap_count: None,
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

    #[test]
    fn raw_int4_and_int8_extraction_and_scalar_dup_order() {
        let tuple = pgarbor_types::tuple::encode_row(&[
            Datum::Text("skip-me".to_string()),
            Datum::Int4(-42),
            Datum::Int8(123_456_789_012),
            Datum::Null,
        ])
        .unwrap();
        let mut stored = Vec::new();
        RowHeader::new(7, 0, 1).encode(1, &mut stored);
        stored.extend_from_slice(&tuple);

        assert_eq!(extract_raw_int4(&stored, 1, 1), Some(Some(-42)));
        assert_eq!(extract_raw_int8(&stored, 1, 2), Some(Some(123_456_789_012)));
        assert_eq!(extract_raw_int4(&stored, 1, 3), Some(None));
        assert_eq!(extract_raw_int8(&stored, 1, 3), Some(None));
        assert_eq!(extract_raw_int4(&stored, 1, 0), None);

        let pairs = [(1i32, 9u64), (1, 12), (2, 3), (2, 7)];
        assert_eq!(check_sorted_scalar_dups(&pairs, &[], false), Err((Some(2), 7)));
        assert_eq!(check_sorted_scalar_dups(&pairs, &[1, 5], true), Err((None, 5)));
        assert_eq!(check_sorted_scalar_dups(&[(1, 1), (2, 2)], &[3, 4], false), Ok(()));
    }

    #[test]
    fn raw_oid_extraction_and_phys_size_matches_physical_module() {
        let env = pgarbor_types::registry::builtin_env();
        let rows: Vec<Vec<Datum>> = vec![
            vec![Datum::Int4(1), Datum::Oid(42), Datum::Text("hello".into()), Datum::Bool(true)],
            vec![Datum::Int4(2), Datum::Null, Datum::Text("a".repeat(130)), Datum::Bool(false)],
            vec![Datum::Int4(3), Datum::Oid(u32::MAX), Datum::Text(String::new()), Datum::Null],
        ];
        let col_types = [oids::INT4, oids::OID, oids::TEXT, oids::BOOL];
        let col_storage = [b'p', b'p', b'x', b'p'];
        let stored_cols: Vec<pgarbor_types::physical::StoredColumn> = col_types
            .iter()
            .zip(col_storage.iter())
            .map(|(&ty, &storage)| pgarbor_types::physical::StoredColumn {
                ty: pgarbor_types::TypeId::of(ty),
                storage: Some(storage),
                compression: pgarbor_types::varlena::Compression::Pglz,
                compressed: false,
                pinned: false,
                toast_target: None,
            })
            .collect();
        for (i, row) in rows.iter().enumerate() {
            let tuple = pgarbor_types::tuple::encode_row(row).unwrap();
            let (expected, _) = pgarbor_types::physical::stored_row(env, &stored_cols, row).unwrap();
            assert_eq!(raw_tuple_phys_size(&tuple, &col_types, &col_storage), Some(expected), "row {i}");
            let mut stored = Vec::new();
            RowHeader::new(7, 0, i as u64 + 1).encode(i as u64 + 1, &mut stored);
            stored.extend_from_slice(&tuple);
            let expected_oid = match row[1] {
                Datum::Oid(v) => Some(v),
                Datum::Null => None,
                _ => unreachable!(),
            };
            assert_eq!(extract_raw_oid(&stored, i as u64 + 1, 1), Some(expected_oid));
        }
    }

    #[test]
    fn radix_sort_u64_pairs_sorts_mixed_values() {
        let mut entries = vec![
            (u64::MAX, 1),
            (0, 2),
            (0x8000_0000_0000_0000, 3),
            (42, 9),
            (42, 4),
            (1 << 45, 5),
        ];
        let mut expected = entries.clone();
        // Pad to trigger radix sort path (>= 128 items).
        for i in 0..200u64 {
            let pair = ((i.wrapping_mul(6364136223846793005)).rotate_left(17), i + 10);
            entries.push(pair);
            expected.push(pair);
        }
        // radix_sort_u64_pairs is a stable sort by the 64-bit key, preserving input order on ties.
        expected.sort_by_key(|&(k, _)| k);
        radix_sort_u64_pairs(&mut entries);
        assert_eq!(entries, expected);
    }
}
