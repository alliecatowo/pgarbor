//! Row encoding and assembly helpers for bulk INSERT fast paths.
use pgarbor_common::{Oid, Result};
use pgarbor_types::physical::{max_align, TUPLE_HEADER};
use pgarbor_types::{oids, Datum, TypeId};

#[path = "dml_insert_encode_plain.rs"]
mod plain;

use self::plain::{build_plain_cols, estimate_plain_row_bytes, try_encode_int4_text_vals, PlainCol};
use crate::rowstore::put_varint;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;
use crate::toast;

pub(super) enum BulkDefault {
    Const(usize, Datum),
    Nextval { slot: usize, seq_oid: Oid, target_ty: TypeId },
}

#[derive(Clone, Copy)]
pub(super) enum SlotSource {
    Null,
    Input(usize),
    Const(usize),
    Seq(usize),
}

/// Precomputed column sources, defaults, and sequence batches shared across bulk encoding and indexing.
pub(super) struct BulkSources<'a> {
    pub(super) sources: &'a [SlotSource],
    pub(super) defaults: &'a [BulkDefault],
    pub(super) seq_batches: &'a [(usize, TypeId, Vec<i64>)],
}

pub(super) fn build_slot_sources(
    td: &TableDesc,
    col_slots: &[usize],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
) -> Vec<SlotSource> {
    let mut sources = vec![SlotSource::Null; td.ncols()];
    for (in_idx, &slot) in col_slots.iter().enumerate() {
        sources[slot] = SlotSource::Input(in_idx);
    }
    for (def_idx, d) in defaults.iter().enumerate() {
        if let BulkDefault::Const(slot, _) = d {
            sources[*slot] = SlotSource::Const(def_idx);
        }
    }
    for (slot, col) in td.cols.iter().enumerate() {
        if col.dropped {
            sources[slot] = SlotSource::Null;
        }
    }
    for (sb_idx, &(slot, _, _)) in seq_batches.iter().enumerate() {
        sources[slot] = SlotSource::Seq(sb_idx);
    }
    sources
}

pub(super) type EncodedPlainRows = (Vec<u32>, Vec<u32>, Vec<u8>);

/// Encode all rows in a batch directly from precomputed `PlainCol` instructions into one
/// contiguous `vals` buffer with `row_hdr` embedded immediately in front of every tuple,
/// computing physical `sizes` and `val_offsets` in the same single pass with zero per-row
/// `Vec<Datum>` allocations and zero secondary tuple-copy pass when rows are placed in-place.
pub(super) fn try_encode_plain_vals(
    ex: &mut Executor,
    td: &TableDesc,
    bulk: &BulkSources<'_>,
    input_rows: &[Vec<Datum>],
    row_hdr: &[u8],
    expected_input_len: usize,
) -> Result<Option<EncodedPlainRows>> {
    let BulkSources { sources, defaults, seq_batches } = *bulk;
    let Some(plan) = build_plain_cols(td, sources, defaults, seq_batches) else {
        return Ok(None);
    };
    let n = input_rows.len();
    let ncols = td.ncols();
    let ncols_is_small = ncols < 128;
    let ncols_byte = ncols as u8;
    let hdr_no_null = max_align(TUPLE_HEADER);
    let hdr_with_null = max_align(TUPLE_HEADER + ncols.div_ceil(8));
    if matches!(plan.as_slice(), [PlainCol::InputInt4(0), PlainCol::InputText(1)]) {
        return try_encode_int4_text_vals(ex, input_rows, row_hdr, hdr_no_null, hdr_with_null);
    }
    let est_row_bytes = estimate_plain_row_bytes(&plan, defaults, input_rows, row_hdr.len());
    let mut sizes = Vec::with_capacity(n);
    let mut offsets = Vec::with_capacity(n + 1);
    let mut vals = Vec::with_capacity(n.saturating_mul(est_row_bytes));
    offsets.push(0u32);
    let mut prefix_buf = [0u8; 32];
    let use_prefix = ncols_is_small && row_hdr.len() <= 30;
    let prefix_len = row_hdr.len() + 2;
    if use_prefix {
        prefix_buf[..row_hdr.len()].copy_from_slice(row_hdr);
        prefix_buf[row_hdr.len()] = 0x01;
        prefix_buf[row_hdr.len() + 1] = ncols_byte;
    }
    let mut ticks = 0u32;
    for (row_idx, input) in input_rows.iter().enumerate() {
        ex.tick(&mut ticks)?;
        if input.len() != expected_input_len {
            return Ok(None);
        }
        let row_start = vals.len();
        let tup_start = if use_prefix {
            vals.extend_from_slice(&prefix_buf[..prefix_len]);
            row_start + row_hdr.len()
        } else {
            vals.extend_from_slice(row_hdr);
            let ts = vals.len();
            vals.push(0x01);
            if ncols_is_small {
                vals.push(ncols_byte);
            } else {
                put_varint(&mut vals, ncols as u64);
            }
            ts
        };
        let mut has_null = false;
        let mut data = 0usize;
        for col_plan in &plan {
            match *col_plan {
                PlainCol::Null => {
                    vals.push(0x00);
                    has_null = true;
                }
                PlainCol::InputBool(idx) => match input[idx] {
                    Datum::Bool(b) => {
                        vals.push(if b { 0x02 } else { 0x01 });
                        data += 1;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputInt2(idx) => match input[idx] {
                    Datum::Int2(v) => {
                        vals.push(0x03);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(2) + 2;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputInt4(idx) => match input[idx] {
                    Datum::Int4(v) => {
                        vals.push(0x04);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(4) + 4;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputOid(idx) => match input[idx] {
                    Datum::Oid(v) => {
                        vals.push(0x15);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(4) + 4;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputInt8(idx) => match input[idx] {
                    Datum::Int8(v) => {
                        vals.push(0x05);
                        vals.extend_from_slice(&v.to_le_bytes());
                        data = data.next_multiple_of(8) + 8;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::InputText(idx) => match &input[idx] {
                    Datum::Text(s) if s.len() <= 126 => {
                        let slen = s.len();
                        vals.push(0x09);
                        vals.push(slen as u8);
                        vals.extend_from_slice(s.as_bytes());
                        data += 1 + slen;
                    }
                    Datum::Null => {
                        vals.push(0x00);
                        has_null = true;
                    }
                    _ => return Ok(None),
                },
                PlainCol::Const { ref bytes, len, align, data_len } => {
                    vals.extend_from_slice(&bytes[..len as usize]);
                    data = data.next_multiple_of(align) + data_len;
                }
                PlainCol::ConstText(def_idx) => {
                    let BulkDefault::Const(_, Datum::Text(ref s)) = defaults[def_idx] else {
                        return Ok(None);
                    };
                    let slen = s.len();
                    vals.push(0x09);
                    vals.push(slen as u8);
                    vals.extend_from_slice(s.as_bytes());
                    data += 1 + slen;
                }
                PlainCol::SeqInt2(sb_idx) => {
                    let v = seq_batches[sb_idx].2[row_idx] as i16;
                    vals.push(0x03);
                    vals.extend_from_slice(&v.to_le_bytes());
                    data = data.next_multiple_of(2) + 2;
                }
                PlainCol::SeqInt4(sb_idx) => {
                    let v = seq_batches[sb_idx].2[row_idx] as i32;
                    vals.push(0x04);
                    vals.extend_from_slice(&v.to_le_bytes());
                    data = data.next_multiple_of(4) + 4;
                }
                PlainCol::SeqInt8(sb_idx) => {
                    let v = seq_batches[sb_idx].2[row_idx];
                    vals.push(0x05);
                    vals.extend_from_slice(&v.to_le_bytes());
                    data = data.next_multiple_of(8) + 8;
                }
            }
            if data > 2032 {
                vals.truncate(row_start);
                return Ok(None);
            }
        }
        let tlen = vals.len() - tup_start;
        if tlen >= toast::MAYBE_LONG {
            vals.truncate(row_start);
            return Ok(None);
        }
        let size = (if has_null { hdr_with_null } else { hdr_no_null }) + data;
        if size > 2032 {
            vals.truncate(row_start);
            return Ok(None);
        }
        let Ok(end) = u32::try_from(vals.len()) else {
            return Ok(None);
        };
        sizes.push(size as u32);
        offsets.push(end);
    }
    Ok(Some((sizes, offsets, vals)))
}

pub(super) fn fill_row_buf(
    td: &TableDesc,
    sources: &[SlotSource],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
    input: &[Datum],
    row_idx: usize,
    row_buf: &mut [Datum],
) {
    for (slot, &src) in sources.iter().enumerate() {
        row_buf[slot] = match src {
            SlotSource::Null => Datum::Null,
            SlotSource::Input(in_idx) => input[in_idx].clone(),
            SlotSource::Const(def_idx) => match &defaults[def_idx] {
                BulkDefault::Const(_, v) => v.clone(),
                BulkDefault::Nextval { .. } => Datum::Null,
            },
            SlotSource::Seq(sb_idx) => {
                let (_, ty, ref vals) = seq_batches[sb_idx];
                let v = vals[row_idx];
                match ty.oid {
                    oids::INT4 => Datum::Int4(v as i32),
                    oids::INT2 => Datum::Int2(v as i16),
                    _ => Datum::Int8(v),
                }
            }
        };
        if td.cols[slot].dropped {
            row_buf[slot] = Datum::Null;
        }
    }
}

/// Fast zero-allocation tuple v1 encoder matching `pgarbor_types::tuple::encode_row` byte-for-byte
/// for common scalar columns (`Null`, `Bool`, `Int2`, `Int4`, `Int8`, `Text`). Returns `false`
/// (leaving `out` unchanged) if any value has another type.
pub(super) fn encode_plain_tuple_into(row: &[Datum], out: &mut Vec<u8>) -> bool {
    let start = out.len();
    out.push(0x01);
    put_varint(out, row.len() as u64);
    for d in row {
        match d {
            Datum::Null => out.push(0x00),
            Datum::Bool(false) => out.push(0x01),
            Datum::Bool(true) => out.push(0x02),
            Datum::Int2(v) => {
                out.push(0x03);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Datum::Int4(v) => {
                out.push(0x04);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Datum::Int8(v) => {
                out.push(0x05);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Datum::Text(s) => {
                out.push(0x09);
                put_varint(out, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
            _ => {
                out.truncate(start);
                return false;
            }
        }
    }
    true
}

pub(super) fn assemble_rows_with_seqs(
    td: &TableDesc,
    col_slots: &[usize],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
    input_rows: Vec<Vec<Datum>>,
) -> Result<Vec<Vec<Datum>>> {
    let ncols = td.ncols();
    let const_defaults: Vec<(usize, &Datum)> = defaults
        .iter()
        .filter_map(|d| match d {
            BulkDefault::Const(slot, v) => Some((*slot, v)),
            BulkDefault::Nextval { .. } => None,
        })
        .collect();
    let mut rows = Vec::with_capacity(input_rows.len());
    for (i, input) in input_rows.into_iter().enumerate() {
        let mut row = Vec::with_capacity(ncols);
        row.resize(ncols, Datum::Null);
        for (&slot, v) in col_slots.iter().zip(input) {
            row[slot] = v;
        }
        for &(slot, v) in &const_defaults {
            row[slot] = v.clone();
        }
        for (slot, col) in td.cols.iter().enumerate() {
            if col.dropped {
                row[slot] = Datum::Null;
            }
        }
        for (slot, target_ty, vals) in seq_batches {
            let v = vals[i];
            row[*slot] = match target_ty.oid {
                oids::INT4 => Datum::Int4(v as i32),
                oids::INT2 => Datum::Int2(v as i16),
                _ => Datum::Int8(v),
            };
        }
        rows.push(row);
    }
    Ok(rows)
}
