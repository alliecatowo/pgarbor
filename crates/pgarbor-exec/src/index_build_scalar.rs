use std::ops::Bound;

use pgarbor_common::Result;
use pgarbor_types::{oids, Datum};

use crate::analyze::sizes;
use crate::index_key;
use crate::index_maint;
use crate::row_order;
use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

use super::index_build_raw::{
    extract_raw_int4_from_tuple, extract_raw_int8_from_tuple, extract_raw_oid_from_tuple,
    split_raw_row, RawHeapAccum, RawHeapSpec,
};
use super::BulkBuildStats;

/// Find the duplicate group with the earliest *second* physical rowid in a sorted `(key, rowid)`
/// slice (plus optional NULL rowids when `nulls_not_distinct` is true).
pub(super) fn check_sorted_scalar_dups<K: Copy + Ord>(
    entries: &[(K, u64)],
    nulls: &[u64],
    nulls_not_distinct: bool,
) -> std::result::Result<(), (Option<K>, u64)> {
    let mut best: Option<(Option<K>, u64)> = None;
    if nulls_not_distinct && nulls.len() >= 2 {
        best = Some((None, nulls[1]));
    }
    let mut i = 0;
    while i < entries.len() {
        let key = entries[i].0;
        let mut j = i + 1;
        while j < entries.len() && entries[j].0 == key {
            j += 1;
        }
        if j - i > 1 {
            let mut min_rowid = entries[i].1;
            let mut second_rowid = entries[i + 1].1;
            if second_rowid < min_rowid {
                std::mem::swap(&mut min_rowid, &mut second_rowid);
            }
            for &(_, r) in &entries[i + 2..j] {
                if r < min_rowid {
                    second_rowid = min_rowid;
                    min_rowid = r;
                } else if r < second_rowid {
                    second_rowid = r;
                }
            }
            if best.is_none_or(|(_, best_second)| second_rowid < best_second) {
                best = Some((Some(key), second_rowid));
            }
        }
        i = j;
    }
    match best {
        Some(dup) => Err(dup),
        None => Ok(()),
    }
}

/// Collected key entries and encoding options for [`emit_scalar_entries`].
struct ScalarEmitInput<K> {
    entries: Vec<(K, u64)>,
    nulls: Vec<u64>,
    already_sorted_strict: bool,
    check: bool,
    key_body_len: usize,
}

fn emit_scalar_entries<K: Copy + Ord>(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    input: ScalarEmitInput<K>,
    encode_body: impl Fn(K, bool, &mut [u8]),
    to_datum: impl Fn(K) -> Datum,
) -> Result<Option<BulkBuildStats>> {
    let ScalarEmitInput { entries, nulls, already_sorted_strict, check, key_body_len } = input;
    let kc = idx.key_cols[0];
    let desc = kc.desc;
    let null_tag = if kc.nulls_first { 0x00u8 } else { 0xFFu8 };
    let deduplicates = index_key::deduplicates(&ex.cx.se.env, idx);
    let oid_bytes = index_key::index_prefix(idx.oid);
    let mut width = sizes::KeyWidth::default();
    let sample_count = entries.len().min(1024);
    for &(k, _) in &entries[..sample_count] {
        if width.full() {
            break;
        }
        let d = to_datum(k);
        width.add(ex, idx, std::iter::once(&d))?;
    }
    let avg_key_width = width.average();
    if idx.unique && (!already_sorted_strict || (idx.nulls_not_distinct && nulls.len() >= 2)) {
        match check_sorted_scalar_dups(&entries, &nulls, idx.nulls_not_distinct) {
            Ok(()) => {}
            Err((dup_key, _)) => {
                if !check {
                    return Ok(None);
                }
                let datum = dup_key.map_or(Datum::Null, &to_datum);
                return Err(index_maint::duplicate_key(ex, td, idx, &[datum])?);
            }
        }
    }
    let written = (entries.len() + nulls.len()) as u64;
    if nulls.is_empty() {
        let key_len = 4 + 1 + key_body_len + if idx.unique { 0 } else { 8 };
        let stride = key_len + 8;
        let mut buf = Vec::with_capacity(entries.len() * stride);
        let mut scratch = [0u8; 29];
        scratch[..4].copy_from_slice(&oid_bytes);
        scratch[4] = 0x80;
        let body_end = 5 + key_body_len;
        if idx.unique {
            for (k, rowid) in entries {
                encode_body(k, desc, &mut scratch[5..body_end]);
                let mut val = rowid.to_be_bytes();
                if deduplicates {
                    index_key::mark_built(&mut val);
                }
                scratch[body_end..body_end + 8].copy_from_slice(&val);
                buf.extend_from_slice(&scratch[..stride]);
            }
        } else {
            for (k, rowid) in entries {
                encode_body(k, desc, &mut scratch[5..body_end]);
                let rbytes = rowid.to_be_bytes();
                scratch[body_end..body_end + 8].copy_from_slice(&rbytes);
                let mut val = rbytes;
                if deduplicates {
                    index_key::mark_built(&mut val);
                }
                scratch[body_end + 8..body_end + 16].copy_from_slice(&val);
                buf.extend_from_slice(&scratch[..stride]);
            }
        }
        ex.txn().put_sorted_fixed(key_len, 8, buf)?;
        return Ok(Some(BulkBuildStats { entries: written, avg_key_width }));
    }
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(entries.len() + nulls.len());
    let push_nulls = |pairs: &mut Vec<(Vec<u8>, Vec<u8>)>| {
        for &rowid in &nulls {
            let own_key = idx.unique && idx.nulls_not_distinct;
            let mut key = Vec::with_capacity(4 + 1 + if own_key { 0 } else { 8 });
            key.extend_from_slice(&oid_bytes);
            key.push(null_tag);
            let rbytes = rowid.to_be_bytes();
            if !own_key {
                key.extend_from_slice(&rbytes);
            }
            let mut val = rbytes.to_vec();
            if deduplicates {
                index_key::mark_built(&mut val);
            }
            pairs.push((key, val));
        }
    };
    if kc.nulls_first {
        push_nulls(&mut pairs);
    }
    let body_end = 5 + key_body_len;
    let mut scratch = [0u8; 13];
    scratch[..4].copy_from_slice(&oid_bytes);
    scratch[4] = 0x80;
    for (k, rowid) in entries {
        let key_len = 4 + 1 + key_body_len + if idx.unique { 0 } else { 8 };
        let mut key = Vec::with_capacity(key_len);
        encode_body(k, desc, &mut scratch[5..body_end]);
        key.extend_from_slice(&scratch[..body_end]);
        let rbytes = rowid.to_be_bytes();
        if !idx.unique {
            key.extend_from_slice(&rbytes);
        }
        let mut val = rbytes.to_vec();
        if deduplicates {
            index_key::mark_built(&mut val);
        }
        pairs.push((key, val));
    }
    if !kc.nulls_first {
        push_nulls(&mut pairs);
    }
    ex.txn().put_sorted_fresh(pairs)?;
    Ok(Some(BulkBuildStats { entries: written, avg_key_width }))
}

/// Stable LSD radix sort over `(order_key, rowid)` pairs for 32-bit order-preserving keys.
/// Skips any 11/11/10-bit pass where all keys share the same bucket.
fn radix_sort_u32_pairs(entries: &mut Vec<(u32, u64)>) {
    if entries.len() < 128 {
        entries.sort_unstable();
        return;
    }
    let mut scratch = vec![(0u32, 0u64); entries.len()];
    let mut src_is_entries = true;
    for (shift, mask, buckets) in [(0u32, 0x7FFu32, 2048usize), (11, 0x7FF, 2048), (22, 0x3FF, 1024)] {
        let src: &[(u32, u64)] = if src_is_entries { entries.as_slice() } else { scratch.as_slice() };
        let first_b = ((src[0].0 >> shift) & mask) as usize;
        let mut counts = [0u32; 2048];
        let mut all_same = true;
        for &(k, _) in src {
            let b = ((k >> shift) & mask) as usize;
            counts[b] += 1;
            if b != first_b {
                all_same = false;
            }
        }
        if all_same {
            continue;
        }
        let mut sum = 0u32;
        for c in &mut counts[..buckets] {
            let n = *c;
            *c = sum;
            sum += n;
        }
        let (src, dst) = if src_is_entries {
            (entries.as_slice(), scratch.as_mut_slice())
        } else {
            (scratch.as_slice(), entries.as_mut_slice())
        };
        for &pair in src {
            let b = ((pair.0 >> shift) & mask) as usize;
            let pos = counts[b] as usize;
            counts[b] = (pos + 1) as u32;
            dst[pos] = pair;
        }
        src_is_entries = !src_is_entries;
    }
    if !src_is_entries {
        entries.copy_from_slice(&scratch);
    }
}

/// Stable LSD radix sort over `(order_key, rowid)` pairs for 64-bit order-preserving keys.
/// Skips any 11-bit pass where all keys share the same bucket.
pub(super) fn radix_sort_u64_pairs(entries: &mut Vec<(u64, u64)>) {
    if entries.len() < 128 {
        entries.sort_unstable();
        return;
    }
    let mut scratch = vec![(0u64, 0u64); entries.len()];
    let mut src_is_entries = true;
    for (shift, mask, buckets) in [
        (0u32, 0x7FFu64, 2048usize),
        (11, 0x7FF, 2048),
        (22, 0x7FF, 2048),
        (33, 0x7FF, 2048),
        (44, 0x7FF, 2048),
        (55, 0x1FF, 512),
    ] {
        let src: &[(u64, u64)] = if src_is_entries { entries.as_slice() } else { scratch.as_slice() };
        let first_b = ((src[0].0 >> shift) & mask) as usize;
        let mut counts = [0u32; 2048];
        let mut all_same = true;
        for &(k, _) in src {
            let b = ((k >> shift) & mask) as usize;
            counts[b] += 1;
            if b != first_b {
                all_same = false;
            }
        }
        if all_same {
            continue;
        }
        let mut sum = 0u32;
        for c in &mut counts[..buckets] {
            let n = *c;
            *c = sum;
            sum += n;
        }
        let (src, dst) = if src_is_entries {
            (entries.as_slice(), scratch.as_mut_slice())
        } else {
            (scratch.as_slice(), entries.as_mut_slice())
        };
        for &pair in src {
            let b = ((pair.0 >> shift) & mask) as usize;
            let pos = counts[b] as usize;
            counts[b] = (pos + 1) as u32;
            dst[pos] = pair;
        }
        src_is_entries = !src_is_entries;
    }
    if !src_is_entries {
        entries.copy_from_slice(&scratch);
    }
}

pub(super) type ScalarIntBuildResult = (BulkBuildStats, bool, Option<(u32, u64)>);

struct CollectedScalarEntries<K> {
    entries: Vec<(K, u64)>,
    nulls: Vec<u64>,
    already_sorted: bool,
    heap_count: Option<(u32, u64)>,
}

fn collect_scalar_entries<K: Copy + Ord>(
    ex: &mut Executor,
    prefix: &[u8; 4],
    next: Option<&[u8; 4]>,
    heap_spec: Option<&RawHeapSpec>,
    extract_okey: impl Fn(&[u8]) -> Option<Option<K>>,
) -> Result<Option<CollectedScalarEntries<K>>> {
    let upper = match next {
        Some(b) => Bound::Excluded(&b[..]),
        None => Bound::Unbounded,
    };
    let mut hc = heap_spec.cloned().map(RawHeapAccum::new);
    let mut ticks = 0u32;
    let mut entries: Vec<(K, u64)> = Vec::new();
    let mut nulls: Vec<u64> = Vec::new();
    let mut already_sorted = true;
    let mut prev_k: Option<K> = None;
    let mut raw_extract_failed = false;
    let raw_done = if let Some(end) = next {
        let visited = ex.cx.txn.visit_prefix_raw(&prefix[..], &end[..], &mut |k, v| {
            let rowid = rowstore::rowid_of_key(k)?;
            let Some((slot, has_long, tuple)) = split_raw_row(v, rowid) else {
                raw_extract_failed = true;
                return Ok(false);
            };
            let Some(extracted) = extract_okey(tuple) else {
                raw_extract_failed = true;
                return Ok(false);
            };
            if let Some(accum) = hc.as_mut() {
                accum.observe_tuple(slot, has_long, tuple);
            }
            match extracted {
                None => nulls.push(rowid),
                Some(okey) => {
                    if let Some(p) = prev_k
                        && p >= okey
                    {
                        already_sorted = false;
                    }
                    prev_k = Some(okey);
                    entries.push((okey, rowid));
                }
            }
            Ok(true)
        })?;
        if raw_extract_failed {
            return Ok(None);
        }
        visited
    } else {
        false
    };
    if !raw_done {
        entries.clear();
        nulls.clear();
        already_sorted = true;
        prev_k = None;
        if let Some(accum) = hc.as_mut() {
            accum.reset();
        }
        let it = ex.cx.txn.scan(Bound::Included(&prefix[..]), upper)?;
        for item in it {
            ex.tick(&mut ticks)?;
            let (k, v) = item?;
            let rowid = rowstore::rowid_of_key(&k)?;
            let Some((slot, has_long, tuple)) = split_raw_row(&v, rowid) else {
                return Ok(None);
            };
            let Some(extracted) = extract_okey(tuple) else {
                return Ok(None);
            };
            if let Some(accum) = hc.as_mut() {
                accum.observe_tuple(slot, has_long, tuple);
            }
            match extracted {
                None => nulls.push(rowid),
                Some(okey) => {
                    if let Some(p) = prev_k
                        && p >= okey
                    {
                        already_sorted = false;
                    }
                    prev_k = Some(okey);
                    entries.push((okey, rowid));
                }
            }
        }
    }
    let heap_count = hc.as_ref().and_then(RawHeapAccum::finish);
    Ok(Some(CollectedScalarEntries { entries, nulls, already_sorted, heap_count }))
}

pub(super) fn try_build_scalar_int_index(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    check: bool,
    heap_spec: Option<&RawHeapSpec>,
) -> Result<Option<ScalarIntBuildResult>> {
    if idx.keys.len() != 1
        || !idx.include.is_empty()
        || idx.predicate.is_some()
        || idx.keys[0].expr.is_some()
        || idx.deferrable
        || idx.is_compared()
        || crate::index_method::handles(idx)
        || idx.key_cols.len() != 1
    {
        return Ok(None);
    }
    let Some(attnum) = idx.keys[0].column else {
        return Ok(None);
    };
    let Ok(col_idx) = usize::try_from(attnum - 1) else {
        return Ok(None);
    };
    let Some(col) = td.cols.get(col_idx) else {
        return Ok(None);
    };
    if col.dropped || col.missing.is_some() || idx.key_cols[0].ty.oid != col.ty.oid {
        return Ok(None);
    }
    let is_int4 = col.ty.oid == oids::INT4;
    let is_oid = col.ty.oid == oids::OID;
    let is_int8 = col.ty.oid == oids::INT8;
    if !is_int4 && !is_oid && !is_int8 {
        return Ok(None);
    }
    if row_order::has_moved_rows(ex, td.oid)? {
        return Ok(None);
    }
    idx.check_usable()?;
    let desc = idx.key_cols[0].desc;
    let prefix = td.oid.to_be_bytes();
    let next = td.oid.checked_add(1).map(u32::to_be_bytes);
    if is_int4 || is_oid {
        let flip32 = if desc { u32::MAX } else { 0 };
        let sign32 = if is_oid { 0u32 } else { 0x8000_0000u32 };
        let Some(mut collected) = collect_scalar_entries(ex, &prefix, next.as_ref(), heap_spec, |tuple| {
            let extracted = if is_oid {
                extract_raw_oid_from_tuple(tuple, col_idx)
            } else {
                extract_raw_int4_from_tuple(tuple, col_idx).map(|opt| opt.map(|x| x as u32))
            };
            extracted.map(|opt| opt.map(|val| (val ^ sign32) ^ flip32))
        })?
        else {
            return Ok(None);
        };
        if !collected.already_sorted {
            radix_sort_u32_pairs(&mut collected.entries);
        }
        let saw_null = !collected.nulls.is_empty();
        let stats = emit_scalar_entries(
            ex,
            td,
            idx,
            ScalarEmitInput {
                entries: collected.entries,
                nulls: collected.nulls,
                already_sorted_strict: collected.already_sorted,
                check,
                key_body_len: 4,
            },
            |v, _d, out| out.copy_from_slice(&v.to_be_bytes()),
            |k| {
                let raw = (k ^ flip32) ^ sign32;
                if is_oid { Datum::Oid(raw) } else { Datum::Int4(raw as i32) }
            },
        )?;
        return Ok(stats.map(|s| (s, saw_null, collected.heap_count)));
    }
    let flip64 = if desc { u64::MAX } else { 0 };
    let Some(mut collected) = collect_scalar_entries(ex, &prefix, next.as_ref(), heap_spec, |tuple| {
        extract_raw_int8_from_tuple(tuple, col_idx)
            .map(|opt| opt.map(|val| ((val as u64) ^ 0x8000_0000_0000_0000) ^ flip64))
    })?
    else {
        return Ok(None);
    };
    if !collected.already_sorted {
        radix_sort_u64_pairs(&mut collected.entries);
    }
    let saw_null = !collected.nulls.is_empty();
    let stats = emit_scalar_entries(
        ex,
        td,
        idx,
        ScalarEmitInput {
            entries: collected.entries,
            nulls: collected.nulls,
            already_sorted_strict: collected.already_sorted,
            check,
            key_body_len: 8,
        },
        |v, _d, out| out.copy_from_slice(&v.to_be_bytes()),
        |k| Datum::Int8(((k ^ flip64) ^ 0x8000_0000_0000_0000) as i64),
    )?;
    Ok(stats.map(|s| (s, saw_null, collected.heap_count)))
}
