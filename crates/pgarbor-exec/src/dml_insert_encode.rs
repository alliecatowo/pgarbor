//! Row encoding and assembly helpers for bulk INSERT fast paths.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::physical::{max_align, TUPLE_HEADER};
use pgarbor_types::{oids, Datum, TypeId};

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

/// Precomputed per-column encoding instruction for the zero-copy plain bulk INSERT slab path.
/// Avoids touching `td.cols`, `col.ty.oid`, `col.storage`, `defaults`, or `sources` inside the
/// per-row loop.
enum PlainCol {
    Null,
    InputBool(usize),
    InputInt2(usize),
    InputInt4(usize),
    InputOid(usize),
    InputInt8(usize),
    InputText(usize),
    Const { bytes: [u8; 9], len: u8, align: usize, data_len: usize },
    ConstText(usize), // index into defaults
    SeqInt2(usize),
    SeqInt4(usize),
    SeqInt8(usize),
}

fn build_plain_cols(
    td: &TableDesc,
    sources: &[SlotSource],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
) -> Option<Vec<PlainCol>> {
    let mut plan = Vec::with_capacity(sources.len());
    for (slot, &src) in sources.iter().enumerate() {
        if matches!(src, SlotSource::Null) {
            plan.push(PlainCol::Null);
            continue;
        }
        let col = &td.cols[slot];
        let ty = col.ty.oid;
        let pc = match src {
            SlotSource::Null => PlainCol::Null,
            SlotSource::Input(in_idx) => match ty {
                oids::BOOL => PlainCol::InputBool(in_idx),
                oids::INT2 => PlainCol::InputInt2(in_idx),
                oids::INT4 => PlainCol::InputInt4(in_idx),
                oids::OID => PlainCol::InputOid(in_idx),
                oids::INT8 => PlainCol::InputInt8(in_idx),
                oids::TEXT | oids::VARCHAR | oids::BPCHAR if col.storage != Some(b'p') => {
                    PlainCol::InputText(in_idx)
                }
                _ => return None,
            },
            SlotSource::Const(def_idx) => {
                let BulkDefault::Const(_, ref d) = defaults[def_idx] else {
                    return None;
                };
                match (d, ty) {
                    (Datum::Null, _) => PlainCol::Null,
                    (Datum::Bool(b), oids::BOOL) => PlainCol::Const {
                        bytes: [if *b { 0x02 } else { 0x01 }, 0, 0, 0, 0, 0, 0, 0, 0],
                        len: 1,
                        align: 1,
                        data_len: 1,
                    },
                    (Datum::Int2(v), oids::INT2) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x03, le[0], le[1], 0, 0, 0, 0, 0, 0],
                            len: 3,
                            align: 2,
                            data_len: 2,
                        }
                    }
                    (Datum::Int4(v), oids::INT4) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x04, le[0], le[1], le[2], le[3], 0, 0, 0, 0],
                            len: 5,
                            align: 4,
                            data_len: 4,
                        }
                    }
                    (Datum::Oid(v), oids::OID) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x15, le[0], le[1], le[2], le[3], 0, 0, 0, 0],
                            len: 5,
                            align: 4,
                            data_len: 4,
                        }
                    }
                    (Datum::Int8(v), oids::INT8) => {
                        let le = v.to_le_bytes();
                        PlainCol::Const {
                            bytes: [0x05, le[0], le[1], le[2], le[3], le[4], le[5], le[6], le[7]],
                            len: 9,
                            align: 8,
                            data_len: 8,
                        }
                    }
                    (Datum::Text(s), oids::TEXT | oids::VARCHAR | oids::BPCHAR)
                        if s.len() <= 126 && col.storage != Some(b'p') =>
                    {
                        PlainCol::ConstText(def_idx)
                    }
                    _ => return None,
                }
            }
            SlotSource::Seq(sb_idx) => {
                let seq_ty = seq_batches[sb_idx].1.oid;
                match (seq_ty, ty) {
                    (oids::INT2, oids::INT2) => PlainCol::SeqInt2(sb_idx),
                    (oids::INT4, oids::INT4) => PlainCol::SeqInt4(sb_idx),
                    (oids::INT8, oids::INT8) => PlainCol::SeqInt8(sb_idx),
                    _ => return None,
                }
            }
        };
        plan.push(pc);
    }
    Some(plan)
}

pub(super) type EncodedPlainRows = (Vec<u32>, Vec<u32>, Vec<u8>);

#[inline]
fn estimate_plain_row_bytes(
    plan: &[PlainCol],
    defaults: &[BulkDefault],
    input_rows: &[Vec<Datum>],
    hdr_len: usize,
) -> usize {
    let mut base = hdr_len + 2;
    let mut text_cols: Vec<usize> = Vec::new();
    for p in plan {
        match *p {
            PlainCol::Null | PlainCol::InputBool(_) => base += 1,
            PlainCol::InputInt2(_) | PlainCol::SeqInt2(_) => base += 3,
            PlainCol::InputInt4(_) | PlainCol::InputOid(_) | PlainCol::SeqInt4(_) => base += 5,
            PlainCol::InputInt8(_) | PlainCol::SeqInt8(_) => base += 9,
            PlainCol::Const { len, .. } => base += len as usize,
            PlainCol::ConstText(def_idx) => {
                if let BulkDefault::Const(_, Datum::Text(ref s)) = defaults[def_idx] {
                    base += 2 + s.len();
                }
            }
            PlainCol::InputText(idx) => text_cols.push(idx),
        }
    }
    if !text_cols.is_empty() && !input_rows.is_empty() {
        let samples = input_rows.len().min(32);
        let step = (input_rows.len() / samples).max(1);
        let mut max_text = 0usize;
        let mut count = 0usize;
        let mut i = 0usize;
        while i < input_rows.len() && count < samples {
            let row = &input_rows[i];
            let mut row_t = 0usize;
            for &idx in &text_cols {
                if let Some(Datum::Text(s)) = row.get(idx) {
                    row_t += 2 + s.len();
                } else {
                    row_t += 1;
                }
            }
            if row_t > max_text {
                max_text = row_t;
            }
            i += step;
            count += 1;
        }
        // Always include the last row so monotonically growing strings never force a late realloc.
        if let Some(last) = input_rows.last() {
            let mut row_t = 0usize;
            for &idx in &text_cols {
                if let Some(Datum::Text(s)) = last.get(idx) {
                    row_t += 2 + s.len();
                } else {
                    row_t += 1;
                }
            }
            if row_t > max_text {
                max_text = row_t;
            }
        }
        base += max_text + 1;
    }
    base.max(16)
}

/// Specialized straight-line encoder for 2-column `(InputInt4(0), InputText(1))` batches.
/// Uses a single preloaded stack buffer per row (`row_hdr + [0x01, 0x02]`), one `extend_from_slice`
/// into `vals` per row, chunked interrupt checks, and zero inner column-dispatch loops.
/// For `slen <= 126`, tuple length `<= 135 < toast::MAYBE_LONG (254)` and physical row size
/// `<= hdr_with_null + 131 << 2032`, so both checks hold unconditionally.
#[inline]
fn try_encode_int4_text_vals(
    ex: &Executor,
    input_rows: &[Vec<Datum>],
    row_hdr: &[u8],
    hdr_no_null: usize,
    hdr_with_null: usize,
) -> Result<Option<EncodedPlainRows>> {
    if row_hdr.len() > 30 {
        return Ok(None);
    }
    let n = input_rows.len();
    let prefix_len = row_hdr.len() + 2;
    let max_row_bytes = prefix_len + 7 + 126;
    if n.checked_mul(max_row_bytes).is_none_or(|b| b > u32::MAX as usize) {
        return Ok(None);
    }
    let mut max_text = 0usize;
    if !input_rows.is_empty() {
        let samples = n.min(32);
        let step = (n / samples).max(1);
        let mut i = 0usize;
        for _ in 0..samples {
            if let Some(Datum::Text(s)) = input_rows[i].get(1) {
                max_text = max_text.max(s.len());
            }
            i += step;
        }
        if let Some(last) = input_rows.last().and_then(|r| r.get(1))
            && let Datum::Text(s) = last {
                max_text = max_text.max(s.len());
            }
    }
    let est_row_bytes = (prefix_len + 7 + max_text + 1).max(16);
    let mut sizes = Vec::with_capacity(n);
    let mut offsets = Vec::with_capacity(n + 1);
    let mut vals = Vec::with_capacity(n.saturating_mul(est_row_bytes));
    offsets.push(0u32);

    let mut row_buf = [0u8; 256];
    row_buf[..row_hdr.len()].copy_from_slice(row_hdr);
    row_buf[row_hdr.len()] = 0x01;
    row_buf[row_hdr.len() + 1] = 0x02;

    let size_no_null_base = (hdr_no_null + 5) as u32;
    let size_null_text_base = (hdr_with_null + 1) as u32;
    let size_int4_null = (hdr_with_null + 4) as u32;
    let size_both_null = hdr_with_null as u32;

    for chunk in input_rows.chunks(1024) {
        ex.check_interrupts()?;
        for input in chunk {
            let [d0, d1] = input.as_slice() else {
                return Ok(None);
            };
            let push_off = |offsets: &mut Vec<u32>, len: usize| -> Result<()> {
                let off = u32::try_from(len).map_err(|_| {
                    PgError::new(
                        SqlState::PROGRAM_LIMIT_EXCEEDED,
                        "bulk INSERT row buffer exceeds u32 offset limit",
                    )
                })?;
                offsets.push(off);
                Ok(())
            };
            match (d0, d1) {
                (Datum::Int4(v), Datum::Text(s)) if s.len() <= 126 => {
                    let slen = s.len();
                    let p = prefix_len;
                    row_buf[p] = 0x04;
                    row_buf[p + 1..p + 5].copy_from_slice(&v.to_le_bytes());
                    row_buf[p + 5] = 0x09;
                    row_buf[p + 6] = slen as u8;
                    row_buf[p + 7..p + 7 + slen].copy_from_slice(s.as_bytes());
                    vals.extend_from_slice(&row_buf[..p + 7 + slen]);
                    sizes.push(size_no_null_base + slen as u32);
                    push_off(&mut offsets, vals.len())?;
                }
                (Datum::Int4(v), Datum::Null) => {
                    let p = prefix_len;
                    row_buf[p] = 0x04;
                    row_buf[p + 1..p + 5].copy_from_slice(&v.to_le_bytes());
                    row_buf[p + 5] = 0x00;
                    vals.extend_from_slice(&row_buf[..p + 6]);
                    sizes.push(size_int4_null);
                    push_off(&mut offsets, vals.len())?;
                }
                (Datum::Null, Datum::Text(s)) if s.len() <= 126 => {
                    let slen = s.len();
                    let p = prefix_len;
                    row_buf[p] = 0x00;
                    row_buf[p + 1] = 0x09;
                    row_buf[p + 2] = slen as u8;
                    row_buf[p + 3..p + 3 + slen].copy_from_slice(s.as_bytes());
                    vals.extend_from_slice(&row_buf[..p + 3 + slen]);
                    sizes.push(size_null_text_base + slen as u32);
                    push_off(&mut offsets, vals.len())?;
                }
                (Datum::Null, Datum::Null) => {
                    let p = prefix_len;
                    row_buf[p] = 0x00;
                    row_buf[p + 1] = 0x00;
                    vals.extend_from_slice(&row_buf[..p + 2]);
                    sizes.push(size_both_null);
                    push_off(&mut offsets, vals.len())?;
                }
                _ => return Ok(None),
            }
        }
    }
    Ok(Some((sizes, offsets, vals)))
}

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
