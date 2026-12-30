//! Bulk plain-table INSERT fast path and its phased helpers.
use std::ops::Bound;

use pgarbor_catalog::model::{acl_mode, Persistence};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, RowHeader};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::InsertSpec;
use pgarbor_sql::ir::{ExprKind, WcoKind};
use pgarbor_types::{oids, tuple, Datum, TypeId};

use super::encode::{
    assemble_rows_with_seqs, build_slot_sources, encode_plain_tuple_into, try_encode_plain_vals,
    BulkDefault,
};
use super::index::{build_bulk_index_run, build_bulk_index_run_sources, BuiltIndexRun};
use super::{check_new_row, insert_row_ref, match_nextval_default, slot_index};
use crate::after;
use crate::constraints;
use crate::index_key;
use crate::index_maint;
use crate::perm;
use crate::row_size;
use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;
use crate::toast;

/// Minimum batch size for the bulk plain-table `INSERT` fast path. Smaller batches stay on the
/// row-by-row path so concurrent single-row writers keep exact per-row key locks and can run in
/// parallel on disjoint keys.
const BULK_INSERT_MIN: usize = 128;

fn reserve_seq_batch_counted(
    ex: &mut Executor,
    seq_oid: Oid,
    params: &pgarbor_core::SequenceParams,
    is_temp: bool,
    n: usize,
) -> Result<Option<Vec<i64>>> {
    let prev_temp = ex.txn().set_temp_writes(is_temp);
    let reserved = ex.txn().reserve_sequence_batch(seq_oid, params, n);
    ex.txn().set_temp_writes(prev_temp);
    if let Ok(Some(vals)) = &reserved
        && let Ok(hits) = i64::try_from(vals.len())
    {
        crate::session_fns::record_seq_io_n(ex, seq_oid, hits);
    }
    reserved
}

/// Check concurrent key locks on the table and every index prefix before touching sequences.
fn has_other_key_locks(ex: &mut Executor, td: &TableDesc) -> bool {
    if td.indexes.len() < 8 {
        let mut prefix_bufs = [[0u8; 4]; 8];
        let mut prefix_refs: [&[u8]; 8] = [&[]; 8];
        prefix_bufs[0] = td.oid.to_be_bytes();
        for (i, idx) in td.indexes.iter().enumerate() {
            prefix_bufs[i + 1] = index_key::index_prefix(idx.oid);
        }
        let n_prefixes = 1 + td.indexes.len();
        for i in 0..n_prefixes {
            prefix_refs[i] = &prefix_bufs[i];
        }
        ex.txn().has_other_key_locks_with_prefixes(&prefix_refs[..n_prefixes])
    } else {
        let mut prefix_bufs: Vec<[u8; 4]> = Vec::with_capacity(1 + td.indexes.len());
        prefix_bufs.push(td.oid.to_be_bytes());
        for idx in &td.indexes {
            prefix_bufs.push(index_key::index_prefix(idx.oid));
        }
        let prefix_refs: Vec<&[u8]> = prefix_bufs.iter().map(|b| &b[..]).collect();
        ex.txn().has_other_key_locks_with_prefixes(&prefix_refs)
    }
}

/// Parse defaults and verify privileges + lock any sequences BEFORE reserving values.
fn parse_bulk_defaults(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &InsertSpec,
) -> Result<Option<(Vec<usize>, Vec<BulkDefault>)>> {
    let mut col_slots: Vec<usize> = Vec::with_capacity(spec.columns.len());
    for &attnum in &spec.columns {
        col_slots.push(slot_index(td, attnum)?);
    }
    let mut defaults: Vec<BulkDefault> = Vec::with_capacity(spec.defaults.len());
    for (attnum, expr) in &spec.defaults {
        let slot = slot_index(td, *attnum)?;
        match &expr.kind {
            ExprKind::Const(d) => defaults.push(BulkDefault::Const(slot, d.clone())),
            _ => {
                let Some((seq_oid, identity, target_ty)) = match_nextval_default(expr) else {
                    return Ok(None);
                };
                if !identity {
                    perm::require_sequence_privilege(ex.se(), seq_oid, acl_mode::USAGE | acl_mode::UPDATE)?;
                }
                if !ex.txn().lock_relation(seq_oid, LockMode::RowExclusive, WaitPolicy::Block)? {
                    return Ok(None);
                }
                defaults.push(BulkDefault::Nextval { slot, seq_oid, target_ty });
            }
        }
    }
    Ok(Some((col_slots, defaults)))
}

/// Check input widths and validate NOT NULL on supplied/const columns in one pass before
/// burning sequence values. Use inline stack masks for tables up to 64 columns.
fn validate_bulk_not_null(
    td: &TableDesc,
    col_slots: &[usize],
    defaults: &[BulkDefault],
    input_rows: &[Vec<Datum>],
) -> bool {
    let ncols = td.ncols();
    let mut supplied_stack = [false; 64];
    let mut seq_stack = [false; 64];
    let mut supplied_heap = Vec::new();
    let mut seq_heap = Vec::new();
    let (supplied_mask, seq_mask): (&mut [bool], &mut [bool]) = if ncols <= 64 {
        (&mut supplied_stack[..ncols], &mut seq_stack[..ncols])
    } else {
        supplied_heap.resize(ncols, false);
        seq_heap.resize(ncols, false);
        (&mut supplied_heap[..], &mut seq_heap[..])
    };
    for &slot in col_slots {
        supplied_mask[slot] = true;
    }
    let mut const_null_fail = false;
    for d in defaults {
        match d {
            BulkDefault::Const(slot, v) => {
                supplied_mask[*slot] = true;
                if v.is_null() && td.cols[*slot].not_null && !td.cols[*slot].dropped {
                    const_null_fail = true;
                }
            }
            BulkDefault::Nextval { slot, .. } => {
                supplied_mask[*slot] = true;
                seq_mask[*slot] = true;
            }
        }
    }
    if const_null_fail {
        return false;
    }
    for (slot, c) in td.cols.iter().enumerate() {
        if !c.dropped && c.not_null && !supplied_mask[slot] {
            return false;
        }
    }
    let need_null_check = col_slots
        .iter()
        .any(|&slot| !td.cols[slot].dropped && td.cols[slot].not_null && !seq_mask[slot]);
    let expected_len = col_slots.len();
    let has_nextval = defaults.iter().any(|d| matches!(d, BulkDefault::Nextval { .. }));
    if need_null_check {
        for input in input_rows.iter() {
            if input.len() != expected_len {
                return false;
            }
            for (&slot, v) in col_slots.iter().zip(input.iter()) {
                if v.is_null() && !td.cols[slot].dropped && td.cols[slot].not_null && !seq_mask[slot] {
                    return false;
                }
            }
        }
    } else if has_nextval {
        for input in input_rows.iter() {
            if input.len() != expected_len {
                return false;
            }
        }
    }
    true
}

/// Fetch existing max key ONCE per unique index via O(log N) backward seek.
fn fetch_existing_maxes(ex: &mut Executor, td: &TableDesc) -> Result<Vec<Option<Vec<u8>>>> {
    let mut existing_maxes: Vec<Option<Vec<u8>>> = Vec::with_capacity(td.indexes.len());
    for idx in &td.indexes {
        if !idx.unique {
            existing_maxes.push(None);
            continue;
        }
        let prefix = index_key::index_prefix(idx.oid);
        let upper = prefix_upper_bound(&prefix);
        let upper_bound = match &upper {
            Some(u) => Bound::Excluded(u.as_slice()),
            None => Bound::Unbounded,
        };
        let max_key = ex
            .txn()
            .scan_rev(Bound::Included(&prefix[..]), upper_bound)?
            .next()
            .transpose()?
            .map(|(k, _)| k);
        existing_maxes.push(max_key);
    }
    Ok(existing_maxes)
}

type SeqBatches = Vec<(usize, TypeId, Vec<i64>)>;

enum SeqBatchOutcome {
    Ready(SeqBatches),
    Done(Option<u64>),
}

/// Reserve sequence blocks (one mutex round-trip per sequence for the entire batch).
fn reserve_bulk_seq_batches(
    ex: &mut Executor,
    td: &TableDesc,
    col_slots: &[usize],
    defaults: &[BulkDefault],
    input_rows: &mut Vec<Vec<Datum>>,
) -> Result<SeqBatchOutcome> {
    let n = input_rows.len();
    let ncols = td.ncols();
    let mut seq_batches: SeqBatches = Vec::new();
    for d in defaults {
        let BulkDefault::Nextval { slot, seq_oid, target_ty, .. } = d else { continue };
        let (params, is_temp) = {
            let snap = ex.se().env.snapshot();
            let Some(seq) = snap.sequence(*seq_oid) else { return Ok(SeqBatchOutcome::Done(None)) };
            let params = pgarbor_core::SequenceParams {
                name: seq.name.clone(),
                increment: seq.increment,
                min_value: seq.min,
                max_value: seq.max,
                start: seq.start,
                cache: seq.cache,
                cycle: seq.cycle,
            };
            (params, seq.persistence == Persistence::Temp)
        };
        let reserved = reserve_seq_batch_counted(ex, *seq_oid, &params, is_temp, n);
        let Some(vals) = reserved? else {
            // Only safe to fall back to row-by-row if no earlier sequence already reserved a block.
            if seq_batches.is_empty() {
                ex.txn().unlock_relation(td.oid, LockMode::Exclusive)?;
                return Ok(SeqBatchOutcome::Done(None));
            }
            let owned_inputs = std::mem::take(input_rows);
            let mut rows = assemble_rows_with_seqs(td, col_slots, defaults, &seq_batches, owned_inputs)?;
            let mut done = 0u64;
            for row in rows.drain(..) {
                let _ = insert_row_ref(ex, td, &row, WcoKind::RlsInsert)?;
                done += 1;
            }
            return Ok(SeqBatchOutcome::Done(Some(done)));
        };
        // Verify narrow integer casts fit before building the batch; if one overflows, replay
        // through the standard cast error path without consuming sequence values twice.
        let mut narrow_overflow = None;
        if target_ty.oid == oids::INT4 {
            narrow_overflow = vals.iter().position(|&v| i32::try_from(v).is_err());
        } else if target_ty.oid == oids::INT2 {
            narrow_overflow = vals.iter().position(|&v| i16::try_from(v).is_err());
        }
        if let Some(bad_pos) = narrow_overflow {
            let mut done = 0u64;
            for i in 0..bad_pos {
                let mut row = vec![Datum::Null; ncols];
                for (&s, v) in col_slots.iter().zip(input_rows[i].iter()) {
                    row[s] = v.clone();
                }
                for d in defaults {
                    if let BulkDefault::Const(s, v) = d {
                        row[*s] = v.clone();
                    }
                }
                for (s, ty, bvals) in &seq_batches {
                    row[*s] = match ty.oid {
                        oids::INT4 => Datum::Int4(bvals[i] as i32),
                        oids::INT2 => Datum::Int2(bvals[i] as i16),
                        _ => Datum::Int8(bvals[i]),
                    };
                }
                row[*slot] = match target_ty.oid {
                    oids::INT4 => Datum::Int4(vals[i] as i32),
                    oids::INT2 => Datum::Int2(vals[i] as i16),
                    _ => Datum::Int8(vals[i]),
                };
                let _ = insert_row_ref(ex, td, &row, WcoKind::RlsInsert)?;
                done += 1;
            }
            let type_name = if target_ty.oid == oids::INT4 { "integer" } else { "smallint" };
            let _ = done;
            return Err(PgError::new(
                pgarbor_common::SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("{type_name} out of range"),
            ));
        }
        seq_batches.push((*slot, *target_ty, vals));
    }
    Ok(SeqBatchOutcome::Ready(seq_batches))
}

fn replay_allocated_rows(
    ex: &mut Executor,
    td: &TableDesc,
    rows: Vec<Vec<Datum>>,
    new_rows: &[(u64, u64, bool)],
) -> Result<u64> {
    let mut done = 0u64;
    let mut ticks = 0u32;
    let mut ready = Vec::new();
    for (i, row) in rows.into_iter().enumerate() {
        ex.tick(&mut ticks)?;
        let (rowid, slot, moved) = new_rows[i];
        check_new_row(ex, td, &row, WcoKind::RlsInsert)?;
        rowstore::insert_heap_allocated(ex, td, &row, rowid, slot, moved)?;
        crate::stat_counts::changed(ex, td, [1, 0, 0]);
        let rechecks = index_maint::insert_entries_with(ex, td, rowid, &row, &mut ready)?;
        after::queue_row_events(ex, td, rowid, None, Some(&row), &rechecks, &[])?;
        constraints::check_routed_wco_system(ex, td)?;
        constraints::check_stored_wco(ex, td, rowid, &row, WcoKind::ViewCheck)?;
        ex.cx.stmt.rows_modified += 1;
        done += 1;
    }
    Ok(done)
}

fn write_index_runs_and_stats(
    ex: &mut Executor,
    td: &TableDesc,
    runs: Vec<BuiltIndexRun>,
    n: usize,
) -> Result<u64> {
    for run in runs {
        match run {
            BuiltIndexRun::Fixed { key_len, val_len, bytes } => {
                ex.txn().put_sorted_fixed(key_len, val_len, bytes)?;
            }
            BuiltIndexRun::Pairs(pairs) => {
                ex.txn().put_sorted_fresh(pairs)?;
            }
        }
    }
    crate::stat_counts::changed(ex, td, [n as i64, 0, 0]);
    ex.cx.stmt.rows_modified += n as u64;
    Ok(n as u64)
}

struct PlainBulkHeader {
    all_in_place: bool,
    xmin: u64,
    cid: u32,
    hdr_len: usize,
}

fn write_plain_bulk_rows(
    ex: &mut Executor,
    td: &TableDesc,
    new_rows: &[(u64, u64, bool)],
    hdr: PlainBulkHeader,
    val_offsets: Vec<u32>,
    vals: Vec<u8>,
) -> Result<()> {
    let PlainBulkHeader { all_in_place, xmin, cid, hdr_len } = hdr;
    let n = new_rows.len();
    let first_vlen = (val_offsets[1] - val_offsets[0]) as usize;
    let all_same_vlen = val_offsets.windows(2).all(|w| (w[1] - w[0]) as usize == first_vlen);
    let oid_be = td.oid.to_be_bytes();
    let mut kbuf = [0u8; 12];
    kbuf[..4].copy_from_slice(&oid_be);
    if all_in_place && all_same_vlen {
        let stride = 12 + first_vlen;
        let mut bytes = Vec::with_capacity(n * stride);
        for (i, &(rowid, _, _)) in new_rows.iter().enumerate() {
            let v_lo = val_offsets[i] as usize;
            kbuf[4..12].copy_from_slice(&rowid.to_be_bytes());
            bytes.extend_from_slice(&kbuf);
            bytes.extend_from_slice(&vals[v_lo..v_lo + first_vlen]);
        }
        ex.txn().put_sorted_fixed(12, first_vlen, bytes)?;
    } else if all_in_place && u32::try_from(n.saturating_mul(12)).is_ok() {
        let mut keys: Vec<u8> = Vec::with_capacity(n * 12);
        for &(rowid, _, _) in new_rows {
            kbuf[4..12].copy_from_slice(&rowid.to_be_bytes());
            keys.extend_from_slice(&kbuf);
        }
        let key_offsets: Vec<u32> = (0..=n as u32).map(|i| i * 12).collect();
        ex.txn().put_sorted_packed(key_offsets, val_offsets, keys, vals)?;
    } else {
        // Rare path: one or more rows were moved/reused slots; rewrite each row with its
        // specific RowHeader while slicing tuple bytes out of `vals`.
        let mut keys: Vec<u8> = Vec::with_capacity(n * 12);
        let mut out_vals: Vec<u8> = Vec::with_capacity(vals.len() + n * 4);
        let mut key_offsets: Vec<u32> = Vec::with_capacity(n + 1);
        let mut out_val_offsets: Vec<u32> = Vec::with_capacity(n + 1);
        key_offsets.push(0);
        out_val_offsets.push(0);
        let mut use_packed = true;
        for (i, &(rowid, slot, moved)) in new_rows.iter().enumerate() {
            kbuf[4..12].copy_from_slice(&rowid.to_be_bytes());
            keys.extend_from_slice(&kbuf);
            let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
            header.encode_with(rowid, &[], &mut out_vals);
            let t_lo = val_offsets[i] as usize + hdr_len;
            let t_hi = val_offsets[i + 1] as usize;
            out_vals.extend_from_slice(&vals[t_lo..t_hi]);
            let (Ok(ko), Ok(vo)) = (u32::try_from(keys.len()), u32::try_from(out_vals.len())) else {
                use_packed = false;
                break;
            };
            key_offsets.push(ko);
            out_val_offsets.push(vo);
        }
        if use_packed {
            ex.txn().put_sorted_packed(key_offsets, out_val_offsets, keys, out_vals)?;
        } else {
            let mut heap_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
            for (i, &(rowid, slot, moved)) in new_rows.iter().enumerate() {
                let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                let t_lo = val_offsets[i] as usize + hdr_len;
                let t_hi = val_offsets[i + 1] as usize;
                let mut val = Vec::with_capacity(t_hi - t_lo + 8);
                header.encode_with(rowid, &[], &mut val);
                val.extend_from_slice(&vals[t_lo..t_hi]);
                heap_entries.push((rowstore::row_key(td.oid, rowid).to_vec(), val));
            }
            ex.txn().put_sorted_fresh(heap_entries)?;
        }
        for &(rowid, slot, moved) in new_rows {
            if moved {
                let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                crate::row_order::place(ex.cx, td.oid, rowid, &header)?;
            }
        }
    }
    Ok(())
}

/// Zero-row-allocation, zero-tuple-copy fast path: for plain scalar batches, encode the common
/// in-place `RowHeader` + tuple v1 bytes straight into the final contiguous `vals` buffer while
/// computing physical `sizes` and `val_offsets` in one pass. When rows are allocated in-place
/// (`!moved && slot == rowid`), `vals` and `val_offsets` are handed straight to
/// `put_sorted_packed` with zero secondary copy.
fn try_insert_plain_bulk(
    ex: &mut Executor,
    td: &TableDesc,
    col_slots: &[usize],
    defaults: &[BulkDefault],
    seq_batches: &SeqBatches,
    existing_maxes: &[Option<Vec<u8>>],
    input_rows: &mut Vec<Vec<Datum>>,
) -> Result<Option<u64>> {
    let n = input_rows.len();
    let expected_len = col_slots.len();
    let slot_sources = build_slot_sources(td, col_slots, defaults, seq_batches);
    let cid = ex.output_command()?;
    let xmin = ex.txn().write_xid();
    let mut hdr_vec = Vec::with_capacity(16);
    RowHeader::new(xmin, cid, 1).encode_with(1, &[], &mut hdr_vec);
    let Some((sizes, val_offsets, vals)) =
        try_encode_plain_vals(ex, td, &slot_sources, defaults, seq_batches, input_rows, &hdr_vec, expected_len)?
    else {
        return Ok(None);
    };
    let new = ex.txn().alloc_rows(td.oid, &sizes, td.fill_reserve)?;
    if new.rows.len() != n {
        return Err(PgError::internal(format!(
            "row id allocation for table {} returned {} ids instead of {}",
            td.oid,
            new.rows.len(),
            n
        )));
    }
    // Fuse ascending-rowid and in-place checks into a single pass over `new.rows`.
    let mut all_ascending_rowids = true;
    let mut all_in_place = true;
    let mut prev_rowid: Option<u64> = None;
    for &(rowid, slot, moved) in &new.rows {
        if let Some(prev) = prev_rowid
            && rowid <= prev {
                all_ascending_rowids = false;
            }
        prev_rowid = Some(rowid);
        if moved || slot != rowid {
            all_in_place = false;
        }
        if !all_ascending_rowids && !all_in_place {
            break;
        }
    }
    let mut index_runs: Option<Vec<BuiltIndexRun>> = if all_ascending_rowids {
        let mut runs = Vec::with_capacity(td.indexes.len());
        let mut ok = true;
        for (idx_pos, idx) in td.indexes.iter().enumerate() {
            match build_bulk_index_run_sources(
                ex,
                td,
                idx,
                &new.rows,
                &slot_sources,
                defaults,
                seq_batches,
                input_rows,
                existing_maxes[idx_pos].as_deref(),
            )? {
                Some(run) => runs.push(run),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        ok.then_some(runs)
    } else {
        None
    };
    if let Some(runs) = index_runs.take() {
        let hdr = PlainBulkHeader { all_in_place, xmin, cid, hdr_len: hdr_vec.len() };
        write_plain_bulk_rows(ex, td, &new.rows, hdr, val_offsets, vals)?;
        return write_index_runs_and_stats(ex, td, runs, n).map(Some);
    }
    // Index validation rejected the fast path: replay assembled rows using the already-allocated
    // rowids/slots so neither sequence values nor page-space allocations are consumed twice.
    let owned_inputs = std::mem::take(input_rows);
    let rows = assemble_rows_with_seqs(td, col_slots, defaults, seq_batches, owned_inputs)?;
    replay_allocated_rows(ex, td, rows, &new.rows).map(Some)
}

/// Encode heap rows in strictly ascending rowid order directly into packed contiguous buffers
/// (avoiding per-row Vec allocations for keys, values, and temporary tuple buffers).
fn write_general_bulk_rows(
    ex: &mut Executor,
    td: &TableDesc,
    rows: &[Vec<Datum>],
    new_rows: &[(u64, u64, bool)],
    sizes: &[u32],
    cid: u32,
) -> Result<()> {
    let n = rows.len();
    let xmin = ex.txn().write_xid();
    let est_val_bytes: usize = sizes.iter().map(|&s| s as usize + 8).sum();
    let mut keys: Vec<u8> = Vec::with_capacity(n * 12);
    let mut vals: Vec<u8> = Vec::with_capacity(est_val_bytes);
    let mut key_offsets: Vec<u32> = Vec::with_capacity(n + 1);
    let mut val_offsets: Vec<u32> = Vec::with_capacity(n + 1);
    key_offsets.push(0);
    val_offsets.push(0);
    let mut has_stamps = false;
    let mut ticks = 0u32;
    let mut use_packed = true;
    for (i, row) in rows.iter().enumerate() {
        ex.tick(&mut ticks)?;
        let (rowid, slot, moved) = new_rows[i];
        keys.extend_from_slice(&rowstore::row_key(td.oid, rowid));
        let val_start = vals.len();
        let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
        header.encode_with(rowid, &[], &mut vals);
        let tuple_start = vals.len();
        let fast_encoded = encode_plain_tuple_into(row, &mut vals);
        if fast_encoded {
            let tlen = vals.len() - tuple_start;
            if tlen >= toast::MAYBE_LONG {
                let long = toast::long_values(ex, td, row, tlen, None, &[])?;
                if !long.is_empty() {
                    let tuple = vals.split_off(tuple_start);
                    vals.truncate(val_start);
                    header.encode_with(rowid, &long, &mut vals);
                    vals.extend_from_slice(&tuple);
                }
            }
        } else {
            vals.truncate(val_start);
            let tuple = rowstore::encode_row(td, row)?;
            if !has_stamps && tuple::has_stamps(row, &tuple) {
                has_stamps = true;
            }
            let long = if tuple.len() < toast::MAYBE_LONG {
                Vec::new()
            } else {
                toast::long_values(ex, td, row, tuple.len(), None, &[])?
            };
            header.encode_with(rowid, &long, &mut vals);
            vals.extend_from_slice(&tuple);
        }
        let (Ok(ko), Ok(vo)) = (u32::try_from(keys.len()), u32::try_from(vals.len())) else {
            use_packed = false;
            break;
        };
        key_offsets.push(ko);
        val_offsets.push(vo);
    }
    if has_stamps {
        ex.txn().note_composite_versions();
    }

    if use_packed {
        ex.txn().put_sorted_packed(key_offsets, val_offsets, keys, vals)?;
        for &(rowid, slot, moved) in new_rows {
            if moved {
                let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                crate::row_order::place(ex.cx, td.oid, rowid, &header)?;
            }
        }
    } else {
        let mut heap_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
        for (i, row) in rows.iter().enumerate() {
            ex.tick(&mut ticks)?;
            let (rowid, slot, moved) = new_rows[i];
            let tuple = rowstore::encode_row(td, row)?;
            if !has_stamps && tuple::has_stamps(row, &tuple) {
                has_stamps = true;
            }
            let long = if tuple.len() < toast::MAYBE_LONG {
                Vec::new()
            } else {
                toast::long_values(ex, td, row, tuple.len(), None, &[])?
            };
            let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
            let mut val = Vec::with_capacity(tuple.len() + 8 + 8 * long.len());
            header.encode_with(rowid, &long, &mut val);
            val.extend_from_slice(&tuple);
            heap_entries.push((rowstore::row_key(td.oid, rowid).to_vec(), val));
        }
        if has_stamps {
            ex.txn().note_composite_versions();
        }
        ex.txn().put_sorted_fresh(heap_entries)?;
        for &(rowid, slot, moved) in new_rows {
            if moved {
                let header = RowHeader { moved, ..RowHeader::new(xmin, cid, slot) };
                crate::row_order::place(ex.cx, td.oid, rowid, &header)?;
            }
        }
    }
    Ok(())
}

/// Bulk plain-table `INSERT` fast path: batches sequence `nextval` reservations, allocates all
/// rowids in one `alloc_rows` call, checks unique B-tree indexes once via `scan_rev(limit 1)`
/// when keys are strictly ascending and uncontended, emits sorted runs directly onto the overlay,
/// and records a single `stat_counts::changed` delta.
///
/// Acquires `Exclusive` (non-blocking) on the target table so no concurrent writer can insert
/// overlapping unique keys or touch rows written without per-row key locks, while still allowing
/// concurrent `SELECT` (`AccessShare`) readers under MVCC.
///
/// Returns `Ok(None)` before any mutation if a precondition fails (e.g., concurrent locks).
/// Once sequence values have been reserved, any per-row constraint or duplicate violation is
/// handled by replaying the already-assembled rows row-by-row so sequences are never double-consumed.
pub(crate) fn insert_rows_bulk(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &InsertSpec,
    input_rows: &mut Vec<Vec<Datum>>,
) -> Result<Option<u64>> {
    let n = input_rows.len();
    if n == 0 {
        return Ok(Some(0));
    }
    if n < BULK_INSERT_MIN || crate::ddl_repl::has_logical_slots(ex) {
        return Ok(None);
    }
    if has_other_key_locks(ex, td) {
        return Ok(None);
    }
    let Some((col_slots, defaults)) = parse_bulk_defaults(ex, td, spec)? else {
        return Ok(None);
    };
    if !validate_bulk_not_null(td, &col_slots, &defaults, input_rows) {
        return Ok(None);
    }

    // Upgrade table lock to Exclusive (NoWait) so concurrent writers cannot bypass skipped per-row
    // key locks; falls back cleanly to row-by-row if any other session holds a conflicting lock.
    if !ex.txn().lock_relation(td.oid, LockMode::Exclusive, WaitPolicy::NoWait)? {
        return Ok(None);
    }

    let existing_maxes = fetch_existing_maxes(ex, td)?;
    let seq_batches = match reserve_bulk_seq_batches(ex, td, &col_slots, &defaults, input_rows)? {
        SeqBatchOutcome::Ready(batches) => batches,
        SeqBatchOutcome::Done(result) => return Ok(result),
    };

    if let Some(done) =
        try_insert_plain_bulk(ex, td, &col_slots, &defaults, &seq_batches, &existing_maxes, input_rows)?
    {
        return Ok(Some(done));
    }

    // General path (non-plain types, long/TOAST rows, or fast-defaulted/stamped values).
    let owned_inputs = std::mem::take(input_rows);
    let rows = assemble_rows_with_seqs(td, &col_slots, &defaults, &seq_batches, owned_inputs)?;

    // Allocate all rowids and slots in one batch.
    let mut sizes = Vec::with_capacity(n);
    for row in &rows {
        sizes.push(row_size::tuple_len(ex, td, row)?);
    }
    let cid = ex.output_command()?;
    let new = ex.txn().alloc_rows(td.oid, &sizes, td.fill_reserve)?;
    if new.rows.len() != n {
        return Err(PgError::internal(format!(
            "row id allocation for table {} returned {} ids instead of {}",
            td.oid,
            new.rows.len(),
            n
        )));
    }
    let all_ascending_rowids = new.rows.windows(2).all(|w| w[0].0 < w[1].0);

    // Build and validate all index runs BEFORE writing anything to the overlay.
    let mut index_runs: Option<Vec<BuiltIndexRun>> = if all_ascending_rowids {
        let mut runs = Vec::with_capacity(td.indexes.len());
        let mut ok = true;
        for (idx_pos, idx) in td.indexes.iter().enumerate() {
            match build_bulk_index_run(ex, td, idx, &new.rows, &rows, existing_maxes[idx_pos].as_deref())? {
                Some(run) => runs.push(run),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        ok.then_some(runs)
    } else {
        None
    };

    // If any index check couldn't use the fast path (e.g., duplicate, descending key, or NULL in
    // unique), replay the already-assembled rows using the already-allocated rowids/slots so
    // neither sequence values nor page-space allocations are consumed a second time.
    let Some(runs) = index_runs.take() else {
        return replay_allocated_rows(ex, td, rows, &new.rows).map(Some);
    };

    write_general_bulk_rows(ex, td, &rows, &new.rows, &sizes, cid)?;
    write_index_runs_and_stats(ex, td, runs, n).map(Some)
}
