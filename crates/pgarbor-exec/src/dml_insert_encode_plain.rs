//! Plain scalar column planning and specialized `(int4, text)` fast-path encoding for bulk INSERT.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::{oids, Datum, TypeId};

use super::{BulkDefault, EncodedPlainRows, SlotSource};
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// Precomputed per-column encoding instruction for the zero-copy plain bulk INSERT slab path.
/// Avoids touching `td.cols`, `col.ty.oid`, `col.storage`, `defaults`, or `sources` inside the
/// per-row loop.
pub(super) enum PlainCol {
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

pub(super) fn build_plain_cols(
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

#[inline]
pub(super) fn estimate_plain_row_bytes(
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
pub(super) fn try_encode_int4_text_vals(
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
