//! Index run builders and eligibility checks for bulk INSERT.
use pgarbor_catalog::model::{IndexMethod, RelKind, TriggerEvent};
use pgarbor_common::Result;
use pgarbor_plan::plan::InsertSpec;
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::{oids, Datum, TypeId};

use super::encode::{fill_row_buf, BulkDefault, SlotSource};
use super::match_nextval_default;
use crate::index_key;
use crate::index_method;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};

/// Build a validated ascending run for one plain B-tree index directly from `sources` without
/// materializing per-row `Vec<Datum>` buffers.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_bulk_index_run_sources(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    new_rows: &[(u64, u64, bool)],
    sources: &[SlotSource],
    defaults: &[BulkDefault],
    seq_batches: &[(usize, TypeId, Vec<i64>)],
    input_rows: &[Vec<Datum>],
    existing_max: Option<&[u8]>,
) -> Result<Option<BuiltIndexRun>> {
    idx.check_usable()?;
    let n = input_rows.len();
    let oid_bytes = index_key::index_prefix(idx.oid);
    if idx.unique && idx.keys.len() == 1 && idx.key_cols.len() == 1 {
        let kc = idx.key_cols[0];
        let col_slot = match idx.keys[0].column {
            Some(a) if a >= 1 => a as usize - 1,
            _ => return Ok(None),
        };
        let Some(&src) = sources.get(col_slot) else {
            return Ok(None);
        };
        if kc.ty.oid == oids::INT4 || kc.ty.oid == oids::OID {
            let is_oid = kc.ty.oid == oids::OID;
            let key_len = 4 + 1 + 4;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut entry = [0u8; 17];
            entry[..4].copy_from_slice(&oid_bytes);
            entry[4] = 0x80;
            let mut prev_okey: Option<u32> = None;
            let flip = if kc.desc { u32::MAX } else { 0 };
            let sign = if is_oid { 0u32 } else { 0x8000_0000u32 };
            if let SlotSource::Seq(sb_idx) = src {
                if is_oid {
                    return Ok(None);
                }
                let (_, ty, ref vals) = seq_batches[sb_idx];
                if ty.oid != oids::INT4 {
                    return Ok(None);
                }
                for (i, &raw_i64) in vals.iter().enumerate() {
                    let okey = ((raw_i64 as i32 as u32) ^ sign) ^ flip;
                    entry[5..9].copy_from_slice(&okey.to_be_bytes());
                    if i == 0
                        && let Some(max_k) = existing_max
                        && &entry[..9] <= max_k
                    {
                        return Ok(None);
                    }
                    if let Some(prev) = prev_okey
                        && okey <= prev
                    {
                        return Ok(None);
                    }
                    prev_okey = Some(okey);
                    entry[9..17].copy_from_slice(&new_rows[i].0.to_be_bytes());
                    bytes.extend_from_slice(&entry);
                }
                return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
            }
            for (i, input) in input_rows.iter().enumerate() {
                let raw: u32 = match src {
                    SlotSource::Input(in_idx) => match input[in_idx] {
                        Datum::Int4(v) if !is_oid => v as u32,
                        Datum::Oid(v) if is_oid => v,
                        _ => return Ok(None),
                    },
                    SlotSource::Const(def_idx) => match defaults[def_idx] {
                        BulkDefault::Const(_, Datum::Int4(v)) if !is_oid => v as u32,
                        BulkDefault::Const(_, Datum::Oid(v)) if is_oid => v,
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                let okey = (raw ^ sign) ^ flip;
                entry[5..9].copy_from_slice(&okey.to_be_bytes());
                if i == 0
                    && let Some(max_k) = existing_max
                    && &entry[..9] <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_okey
                    && okey <= prev
                {
                    return Ok(None);
                }
                prev_okey = Some(okey);
                entry[9..17].copy_from_slice(&new_rows[i].0.to_be_bytes());
                bytes.extend_from_slice(&entry);
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
        if kc.ty.oid == oids::INT8 {
            let key_len = 4 + 1 + 8;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut entry = [0u8; 21];
            entry[..4].copy_from_slice(&oid_bytes);
            entry[4] = 0x80;
            let mut prev_okey: Option<u64> = None;
            let flip = if kc.desc { u64::MAX } else { 0 };
            if let SlotSource::Seq(sb_idx) = src {
                let (_, ty, ref vals) = seq_batches[sb_idx];
                if ty.oid != oids::INT8 {
                    return Ok(None);
                }
                for (i, &raw) in vals.iter().enumerate() {
                    let okey = ((raw as u64) ^ 0x8000_0000_0000_0000) ^ flip;
                    entry[5..13].copy_from_slice(&okey.to_be_bytes());
                    if i == 0
                        && let Some(max_k) = existing_max
                        && &entry[..13] <= max_k
                    {
                        return Ok(None);
                    }
                    if let Some(prev) = prev_okey
                        && okey <= prev
                    {
                        return Ok(None);
                    }
                    prev_okey = Some(okey);
                    entry[13..21].copy_from_slice(&new_rows[i].0.to_be_bytes());
                    bytes.extend_from_slice(&entry);
                }
                return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
            }
            for (i, input) in input_rows.iter().enumerate() {
                let raw: i64 = match src {
                    SlotSource::Input(in_idx) => match input[in_idx] {
                        Datum::Int8(v) => v,
                        _ => return Ok(None),
                    },
                    SlotSource::Const(def_idx) => match defaults[def_idx] {
                        BulkDefault::Const(_, Datum::Int8(v)) => v,
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                let okey = ((raw as u64) ^ 0x8000_0000_0000_0000) ^ flip;
                entry[5..13].copy_from_slice(&okey.to_be_bytes());
                if i == 0
                    && let Some(max_k) = existing_max
                    && &entry[..13] <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_okey
                    && okey <= prev
                {
                    return Ok(None);
                }
                prev_okey = Some(okey);
                entry[13..21].copy_from_slice(&new_rows[i].0.to_be_bytes());
                bytes.extend_from_slice(&entry);
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
    }
    let mut row_buf = vec![Datum::Null; td.ncols()];
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
    let mut ascending = true;
    for (i, input) in input_rows.iter().enumerate() {
        fill_row_buf(td, sources, defaults, seq_batches, input, i, &mut row_buf);
        let rowid = new_rows[i].0;
        let Some(e) = index_key::make_entry(ex, idx, rowid, &row_buf)? else {
            return Ok(None);
        };
        if idx.unique && e.probe.is_none() {
            return Ok(None);
        }
        e.check_size(ex, idx, rowid, &row_buf)?;
        if idx.unique {
            if i == 0
                && let Some(max_k) = existing_max
                && e.key.as_slice() <= max_k
            {
                return Ok(None);
            }
            if let Some((prev, _)) = pairs.last()
                && e.key <= *prev
            {
                return Ok(None);
            }
        } else if let Some((prev, _)) = pairs.last()
            && e.key <= *prev
        {
            ascending = false;
        }
        pairs.push((e.key, e.value));
    }
    if !idx.unique && !ascending {
        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for w in pairs.windows(2) {
            if w[0].0 == w[1].0 {
                return Ok(None);
            }
        }
    }
    Ok(Some(BuiltIndexRun::Pairs(pairs)))
}

fn plain_btree_index(idx: &IndexDesc) -> bool {
    idx.valid
        && idx.stale.is_none()
        && idx.method == IndexMethod::Btree
        && idx.exclusion.is_empty()
        && !idx.deferrable
        && !idx.is_compared()
        && !index_method::handles(idx)
        && idx.predicate.is_none()
        && idx.include.is_empty()
        && !idx.keys.is_empty()
        && idx.keys.iter().all(|k| k.expr.is_none() && k.column.is_some())
}

/// Whether `INSERT` can run through [`insert_rows_bulk`] (plain heap table, no triggers, no FKs,
/// no RLS/WCO, no checks, no `ON CONFLICT`, no `RETURNING`, no savepoints/open read views).
pub(crate) fn can_bulk_insert(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &InsertSpec,
    returning_empty: bool,
    carried_empty: bool,
    wco_empty: bool,
) -> Result<bool> {
    if td.kind != RelKind::Table
        || spec.on_conflict.is_some()
        || !returning_empty
        || !carried_empty
        || !wco_empty
        || !spec.supplied_checks.is_empty()
        || !spec.generated.is_empty()
        || !td.fks_out.is_empty()
        || !td.fks_in.is_empty()
        || !td.checks.is_empty()
        || !td.virtual_not_null.is_empty()
        || !td.unfinished.is_empty()
        || td.renamed_labels.is_some()
        || ex.cx.stmt.view.is_some()
        || !ex.txn().can_bulk_insert()
    {
        return Ok(false);
    }
    let snap = ex.se().env.snapshot();
    let Some(rel) = snap.relation(td.oid) else { return Ok(false) };
    if rel.row_security || rel.force_row_security {
        return Ok(false);
    }
    if snap.triggers_of(td.oid).any(|t| {
        t.events.contains(&TriggerEvent::Insert)
            && (t.row || t.old_table.is_some() || t.new_table.is_some())
    }) {
        return Ok(false);
    }
    if !td.indexes.iter().all(plain_btree_index) {
        return Ok(false);
    }
    for &attnum in &spec.columns {
        if td.col(attnum).is_none() {
            return Ok(false);
        }
    }
    for (attnum, expr) in &spec.defaults {
        if td.col(*attnum).is_none() {
            return Ok(false);
        }
        let ok = matches!(expr.kind, ExprKind::Const(_)) || match_nextval_default(expr).is_some();
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn encode_int4_key_body(v: i32, desc: bool) -> [u8; 4] {
    let mut b = ((v as u32) ^ 0x8000_0000).to_be_bytes();
    if desc {
        for byte in &mut b {
            *byte = !*byte;
        }
    }
    b
}

fn encode_int8_key_body(v: i64, desc: bool) -> [u8; 8] {
    let mut b = ((v as u64) ^ 0x8000_0000_0000_0000).to_be_bytes();
    if desc {
        for byte in &mut b {
            *byte = !*byte;
        }
    }
    b
}

pub(super) enum BuiltIndexRun {
    Fixed { key_len: usize, val_len: usize, bytes: Vec<u8> },
    Pairs(Vec<(Vec<u8>, Vec<u8>)>),
}

/// Build a validated ascending run for one plain B-tree index over `(rowid, row)` pairs.
/// Returns `Ok(None)` if any unique key is NULL, duplicate, descending, or `<= existing_max`,
/// or if any entry exceeds inline size checks.
pub(super) fn build_bulk_index_run(
    ex: &mut Executor,
    td: &TableDesc,
    idx: &IndexDesc,
    new_rows: &[(u64, u64, bool)],
    rows: &[Vec<Datum>],
    existing_max: Option<&[u8]>,
) -> Result<Option<BuiltIndexRun>> {
    idx.check_usable()?;
    let n = rows.len();
    let oid_bytes = index_key::index_prefix(idx.oid);
    // Fast packed path for single-column unique Int4/Int8 indexes.
    if idx.unique && idx.keys.len() == 1 && idx.key_cols.len() == 1 {
        let kc = idx.key_cols[0];
        let col_slot = match idx.keys[0].column {
            Some(a) if a >= 1 => a as usize - 1,
            _ => return Ok(None),
        };
        if kc.ty.oid == oids::INT4 {
            let key_len = 4 + 1 + 4;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut prev_key: Option<[u8; 9]> = None;
            for (i, row) in rows.iter().enumerate() {
                let Some(Datum::Int4(v)) = row.get(col_slot) else {
                    return Ok(None);
                };
                let body = encode_int4_key_body(*v, kc.desc);
                let key = [
                    oid_bytes[0], oid_bytes[1], oid_bytes[2], oid_bytes[3],
                    0x80, body[0], body[1], body[2], body[3],
                ];
                if i == 0
                    && let Some(max_k) = existing_max
                    && key.as_slice() <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_key
                    && key <= prev
                {
                    return Ok(None);
                }
                prev_key = Some(key);
                bytes.extend_from_slice(&key);
                bytes.extend_from_slice(&new_rows[i].0.to_be_bytes());
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
        if kc.ty.oid == oids::INT8 {
            let key_len = 4 + 1 + 8;
            let stride = key_len + 8;
            let mut bytes = Vec::with_capacity(n * stride);
            let mut prev_key: Option<[u8; 13]> = None;
            for (i, row) in rows.iter().enumerate() {
                let Some(Datum::Int8(v)) = row.get(col_slot) else {
                    return Ok(None);
                };
                let body = encode_int8_key_body(*v, kc.desc);
                let key = [
                    oid_bytes[0], oid_bytes[1], oid_bytes[2], oid_bytes[3],
                    0x80, body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
                ];
                if i == 0
                    && let Some(max_k) = existing_max
                    && key.as_slice() <= max_k
                {
                    return Ok(None);
                }
                if let Some(prev) = prev_key
                    && key <= prev
                {
                    return Ok(None);
                }
                prev_key = Some(key);
                bytes.extend_from_slice(&key);
                bytes.extend_from_slice(&new_rows[i].0.to_be_bytes());
            }
            return Ok(Some(BuiltIndexRun::Fixed { key_len, val_len: 8, bytes }));
        }
    }
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(n);
    let mut ascending = true;
    for (i, row) in rows.iter().enumerate() {
        let rowid = new_rows[i].0;
        let Some(e) = index_key::make_entry(ex, idx, rowid, row)? else {
            return Ok(None);
        };
        if idx.unique && e.probe.is_none() {
            return Ok(None);
        }
        e.check_size(ex, idx, rowid, row)?;
        if idx.unique {
            if i == 0
                && let Some(max_k) = existing_max
                && e.key.as_slice() <= max_k
            {
                return Ok(None);
            }
            if let Some((prev, _)) = pairs.last()
                && e.key <= *prev
            {
                return Ok(None);
            }
        } else if let Some((prev, _)) = pairs.last()
            && e.key <= *prev
        {
            ascending = false;
        }
        pairs.push((e.key, e.value));
    }
    if !idx.unique && !ascending {
        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for w in pairs.windows(2) {
            if w[0].0 == w[1].0 {
                return Ok(None);
            }
        }
    }
    let _ = td;
    Ok(Some(BuiltIndexRun::Pairs(pairs)))
}
