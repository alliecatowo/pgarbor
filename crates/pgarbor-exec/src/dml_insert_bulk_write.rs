//! Write and replay helpers for bulk plain-table INSERT, split from `dml_insert_bulk.rs`.
use pgarbor_common::{PgError, Result, RowHeader};
use pgarbor_sql::ir::WcoKind;
use pgarbor_types::{tuple, Datum};

use super::super::encode::{
    assemble_rows_with_seqs, build_slot_sources, encode_plain_tuple_into, try_encode_plain_vals,
    BulkDefault, BulkSources,
};
use super::super::index::{build_bulk_index_run_sources, BuiltIndexRun};
use super::super::check_new_row;
use super::SeqBatches;
use crate::after;
use crate::constraints;
use crate::index_maint;
use crate::rowstore;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;
use crate::toast;

pub(super) fn replay_allocated_rows(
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

pub(super) fn write_index_runs_and_stats(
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
pub(super) fn try_insert_plain_bulk(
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
    let bulk = BulkSources { sources: &slot_sources, defaults, seq_batches };
    let Some((sizes, val_offsets, vals)) =
        try_encode_plain_vals(ex, td, &bulk, input_rows, &hdr_vec, expected_len)?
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
                &bulk,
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
pub(super) fn write_general_bulk_rows(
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
