use super::*;

// CONTRACT
/// Parse + validate a leaf payload into cell spans. All failures are
/// `error::invalid_page(id, <reason>)` (XX001) — never panic on any input bytes. Checks:
/// payload shorter than header/slot array ("truncated leaf header"); level != 0
/// ("leaf with level <l>"); slot offset < header+slots or cell header/key/value past payload end
/// ("cell <i> out of bounds"); vtag not 0/1 ("cell <i> has unknown value tag <t>"); overflow
/// cell whose 8-byte first PageId is 0 ("cell <i> has null overflow pointer"); keys not strictly
/// ascending ("keys out of order at cell <i>"). `nkeys == 0` is accepted (doctor reports it).
/// Whether an overflow `vlen` exceeds `max_inline_value` is NOT checked here (doctor does).
/// Example: payload `[1,0, 0,0, 6,0, 1,0, 0, 1,0,0,0, b'k', b'v']` → one span: key "k" at 13,
/// inline value "v" at 14 (nkeys=1, level=0, slot0=6, key_len=1, vtag=0, vlen=1).
/// Parse + validate a leaf payload into a reusable `spans` buffer. All failures are
/// `error::invalid_page(id, <reason>)` (XX001) — never panic on any input bytes.
/// Validate a leaf header and slot-array bounds, returning `(nkeys, slots_end)`.
#[inline(always)]
pub(crate) fn leaf_header(id: PageId, payload: &[u8]) -> Result<(usize, usize)> {
    if payload.len() < LEAF_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    if level != 0 {
        return Err(error::invalid_page(id, format!("leaf with level {level}")));
    }
    let slots_end = LEAF_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    Ok((nkeys, slots_end))
}

/// Validate and decode the span for a single leaf cell `i` (`i < nkeys`).
#[inline(always)]
pub(crate) fn leaf_cell_at(id: PageId, payload: &[u8], slots_end: usize, i: usize, payload_fits_u32: bool) -> Result<LeafSpan> {
    let slot_at = LEAF_HEADER_LEN + i * SLOT_LEN;
    let off = u16::from_le_bytes([payload[slot_at], payload[slot_at + 1]]) as usize;
    if off < slots_end {
        return Err(cell_oob(id, i));
    }
    let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
    if cell.len() < LEAF_CELL_OVERHEAD {
        return Err(cell_oob(id, i));
    }
    let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
    let vtag = cell[2];
    let vlen = u32::from_le_bytes([cell[3], cell[4], cell[5], cell[6]]);
    let key_end_rel = LEAF_CELL_OVERHEAD + key_len;
    if cell.len() < key_end_rel {
        return Err(cell_oob(id, i));
    }
    if vtag == VTAG_INLINE {
        let val_end_rel = key_end_rel.checked_add(vlen as usize).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < val_end_rel {
            return Err(cell_oob(id, i));
        }
    } else if vtag == VTAG_OVERFLOW {
        let val_end_rel = key_end_rel.checked_add(OVERFLOW_REF_LEN).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < val_end_rel {
            return Err(cell_oob(id, i));
        }
        let first = u64::from_le_bytes([
            cell[key_end_rel],
            cell[key_end_rel + 1],
            cell[key_end_rel + 2],
            cell[key_end_rel + 3],
            cell[key_end_rel + 4],
            cell[key_end_rel + 5],
            cell[key_end_rel + 6],
            cell[key_end_rel + 7],
        ]);
        if first == 0 {
            return Err(error::invalid_page(id, format!("cell {i} has null overflow pointer")));
        }
    } else {
        return Err(error::invalid_page(id, format!("cell {i} has unknown value tag {vtag}")));
    }
    let key_start = off + LEAF_CELL_OVERHEAD;
    let val_start = off + key_end_rel;
    if payload_fits_u32 {
        Ok(LeafSpan {
            key_start: key_start as u32,
            key_len: key_len as u32,
            vtag,
            val_start: val_start as u32,
            vlen,
        })
    } else {
        Ok(LeafSpan {
            key_start: span_u32(key_start, id, i)?,
            key_len: key_len as u32,
            vtag,
            val_start: span_u32(val_start, id, i)?,
            vlen,
        })
    }
}

/// Binary-search `slot[lo..nkeys]` directly for `key`, validating every probed cell (slot bounds,
/// cell bounds, vtag, null overflow pointer, and strict ascending order among probed keys).
/// If `lo_bound` is provided, the caller guarantees `lo_bound < key`.
fn leaf_find_cell_direct_from<'a>(
    id: PageId,
    payload: &'a [u8],
    slots_end: usize,
    mut lo: usize,
    mut hi: usize,
    mut lo_key: Option<&'a [u8]>,
    key: &[u8],
) -> Result<Option<(usize, LeafSpan)>> {
    let payload_fits_u32 = u32::try_from(payload.len()).is_ok();
    let mut hi_key: Option<&'a [u8]> = None;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let span = leaf_cell_at(id, payload, slots_end, mid, payload_fits_u32)?;
        let mid_key = span_key(payload, &span);
        match mid_key.cmp(key) {
            std::cmp::Ordering::Equal => return Ok(Some((mid, span))),
            std::cmp::Ordering::Less => {
                if let Some(lk) = lo_key
                    && mid_key <= lk
                {
                    return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
                }
                lo_key = Some(mid_key);
                lo = mid + 1;
            }
            std::cmp::Ordering::Greater => {
                if let Some(hk) = hi_key
                    && mid_key >= hk
                {
                    return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
                }
                hi_key = Some(mid_key);
                hi = mid;
            }
        }
    }
    Ok(None)
}

/// Direct O(log N) binary-search lookup on a leaf payload using the slot array, without parsing
/// untouched cells or allocating a spans vector.
pub(crate) fn leaf_get_direct<'a>(id: PageId, payload: &'a [u8], key: &[u8]) -> Result<Option<LeafValueRef<'a>>> {
    let (nkeys, slots_end) = leaf_header(id, payload)?;
    Ok(leaf_find_cell_direct_from(id, payload, slots_end, 0, nkeys, None, key)?
        .map(|(_, span)| span_value(payload, &span)))
}

/// Outcome of attempting an in-place same-size inline leaf replace via direct slot binary search.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeafInPlaceOutcome {
    /// Every op matched an existing inline cell with identical bytes (no page write needed).
    Unchanged,
    /// Every op matched an existing inline cell with identical value byte length; payload cloned
    /// once with only the changed value bytes overwritten.
    Replaced(Vec<u8>),
    /// Caller must fall back to the general path (insert, delete, length change, overflow,
    /// underflow, non-ascending ops, oversized page, or batch > `MAX_INPLACE_LEAF_OPS`).
    Fallback,
}

const MAX_INPLACE_LEAF_OPS: usize = 16;

/// Try applying strictly ascending inline `Put` ops in place on a leaf payload without running
/// `leaf_spans_into`, shifting slots, or re-encoding cells.
pub(crate) fn leaf_replace_same_size_inline(
    id: PageId,
    payload: &[u8],
    ops: &[(&[u8], Option<&[u8]>)],
    max_inline: usize,
    min_len: usize,
    cap: usize,
) -> Result<LeafInPlaceOutcome> {
    if ops.is_empty() {
        return Ok(LeafInPlaceOutcome::Unchanged);
    }
    let (nkeys, slots_end) = leaf_header(id, payload)?;
    if ops.len() > MAX_INPLACE_LEAF_OPS || payload.len() > cap || nkeys < ops.len() {
        return Ok(LeafInPlaceOutcome::Fallback);
    }
    if ops.len() == 1 {
        let (key, Some(val)) = ops[0] else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if val.len() > max_inline {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let Some((_idx, span)) = leaf_find_cell_direct_from(id, payload, slots_end, 0, nkeys, None, key)? else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if span.vtag != VTAG_INLINE || span.vlen as usize != val.len() {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let start = span.val_start as usize;
        let end = start + val.len();
        if &payload[start..end] == val {
            return Ok(LeafInPlaceOutcome::Unchanged);
        }
        if payload.len() < min_len {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let mut out = payload.to_vec();
        out[start..end].copy_from_slice(val);
        return Ok(LeafInPlaceOutcome::Replaced(out));
    }

    let mut patches: [(usize, usize); MAX_INPLACE_LEAF_OPS] = [(0, 0); MAX_INPLACE_LEAF_OPS];
    let mut patch_count = 0usize;
    let mut lo = 0usize;
    let mut prev_key: Option<&[u8]> = None;
    for (op_idx, &(key, op_val)) in ops.iter().enumerate() {
        let Some(val) = op_val else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if val.len() > max_inline {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        if prev_key.is_some_and(|prev| key <= prev) {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let Some((idx, span)) = leaf_find_cell_direct_from(id, payload, slots_end, lo, nkeys, prev_key, key)? else {
            return Ok(LeafInPlaceOutcome::Fallback);
        };
        if span.vtag != VTAG_INLINE || span.vlen as usize != val.len() {
            return Ok(LeafInPlaceOutcome::Fallback);
        }
        let start = span.val_start as usize;
        let end = start + val.len();
        if &payload[start..end] != val {
            patches[patch_count] = (start, op_idx);
            patch_count += 1;
        }
        lo = idx + 1;
        prev_key = Some(key);
    }
    if patch_count == 0 {
        return Ok(LeafInPlaceOutcome::Unchanged);
    }
    if payload.len() < min_len {
        return Ok(LeafInPlaceOutcome::Fallback);
    }
    let mut out = payload.to_vec();
    for &(start, op_idx) in &patches[..patch_count] {
        if let Some(val) = ops[op_idx].1 {
            out[start..start + val.len()].copy_from_slice(val);
        }
    }
    Ok(LeafInPlaceOutcome::Replaced(out))
}

pub(crate) fn leaf_spans_into(id: PageId, payload: &[u8], spans: &mut Vec<LeafSpan>) -> Result<()> {
    spans.clear();
    if payload.len() < LEAF_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    if level != 0 {
        return Err(error::invalid_page(id, format!("leaf with level {level}")));
    }
    let slots_end = LEAF_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated leaf header"));
    }
    let payload_fits_u32 = u32::try_from(payload.len()).is_ok();
    spans.reserve(nkeys);
    let slot_bytes = &payload[LEAF_HEADER_LEN..slots_end];
    let mut prev: Option<&[u8]> = None;
    for (i, slot) in slot_bytes.chunks_exact(SLOT_LEN).enumerate() {
        let off = u16::from_le_bytes([slot[0], slot[1]]) as usize;
        if off < slots_end {
            return Err(cell_oob(id, i));
        }
        let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < LEAF_CELL_OVERHEAD {
            return Err(cell_oob(id, i));
        }
        let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
        let vtag = cell[2];
        let vlen = u32::from_le_bytes([cell[3], cell[4], cell[5], cell[6]]);
        let key_end_rel = LEAF_CELL_OVERHEAD + key_len;
        let key = cell.get(LEAF_CELL_OVERHEAD..key_end_rel).ok_or_else(|| cell_oob(id, i))?;
        if vtag == VTAG_INLINE {
            let val_end_rel = key_end_rel.checked_add(vlen as usize).ok_or_else(|| cell_oob(id, i))?;
            if cell.len() < val_end_rel {
                return Err(cell_oob(id, i));
            }
        } else if vtag == VTAG_OVERFLOW {
            let val_end_rel = key_end_rel.checked_add(OVERFLOW_REF_LEN).ok_or_else(|| cell_oob(id, i))?;
            if cell.len() < val_end_rel {
                return Err(cell_oob(id, i));
            }
            let first = u64::from_le_bytes([
                cell[key_end_rel],
                cell[key_end_rel + 1],
                cell[key_end_rel + 2],
                cell[key_end_rel + 3],
                cell[key_end_rel + 4],
                cell[key_end_rel + 5],
                cell[key_end_rel + 6],
                cell[key_end_rel + 7],
            ]);
            if first == 0 {
                return Err(error::invalid_page(id, format!("cell {i} has null overflow pointer")));
            }
        } else {
            return Err(error::invalid_page(id, format!("cell {i} has unknown value tag {vtag}")));
        }
        if let Some(p) = prev
            && key <= p
        {
            return Err(error::invalid_page(id, format!("keys out of order at cell {i}")));
        }
        prev = Some(key);
        let key_start = off + LEAF_CELL_OVERHEAD;
        let val_start = off + key_end_rel;
        if payload_fits_u32 {
            spans.push(LeafSpan {
                key_start: key_start as u32,
                key_len: key_len as u32,
                vtag,
                val_start: val_start as u32,
                vlen,
            });
        } else {
            spans.push(LeafSpan {
                key_start: span_u32(key_start, id, i)?,
                key_len: key_len as u32,
                vtag,
                val_start: span_u32(val_start, id, i)?,
                vlen,
            });
        }
    }
    Ok(())
}

pub fn leaf_spans(id: PageId, payload: &[u8]) -> Result<Vec<LeafSpan>> {
    let mut spans = Vec::new();
    leaf_spans_into(id, payload, &mut spans)?;
    Ok(spans)
}

// CONTRACT
/// Parse + validate an internal payload. Returns `(level, first_child, spans)`. Errors as for
/// `leaf_spans` plus: level 0 ("internal node with level 0"), nkeys 0 ("internal node without
/// separators"), any child (incl. first) == 0 ("null child pointer at <i>").
/// Validate an internal node header and slot-array bounds, returning
/// `(level, first_child, nkeys, slots_end)`.
#[inline(always)]
pub(crate) fn internal_header(id: PageId, payload: &[u8]) -> Result<(u16, PageId, usize, usize)> {
    if payload.len() < INTERNAL_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    let first_child = u64::from_le_bytes([
        payload[4], payload[5], payload[6], payload[7], payload[8], payload[9], payload[10], payload[11],
    ]);
    if level == 0 {
        return Err(error::invalid_page(id, "internal node with level 0"));
    }
    if nkeys == 0 {
        return Err(error::invalid_page(id, "internal node without separators"));
    }
    if first_child == 0 {
        return Err(error::invalid_page(id, "null child pointer at 0"));
    }
    let slots_end = INTERNAL_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    Ok((level, PageId(first_child), nkeys, slots_end))
}

/// Validate and decode a single internal cell `i` (`i < nkeys`), returning
/// `(child_id, child_byte_offset, separator_key)`.
#[inline(always)]
pub(crate) fn internal_cell_at(
    id: PageId,
    payload: &[u8],
    slots_end: usize,
    i: usize,
) -> Result<(PageId, usize, &[u8])> {
    let slot_at = INTERNAL_HEADER_LEN + i * SLOT_LEN;
    let off = u16::from_le_bytes([payload[slot_at], payload[slot_at + 1]]) as usize;
    if off < slots_end {
        return Err(cell_oob(id, i));
    }
    let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
    if cell.len() < INTERNAL_CELL_OVERHEAD {
        return Err(cell_oob(id, i));
    }
    let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
    let child = u64::from_le_bytes([
        cell[2], cell[3], cell[4], cell[5], cell[6], cell[7], cell[8], cell[9],
    ]);
    if child == 0 {
        // Cell i carries child i + 1 (child 0 is the header's first child).
        return Err(error::invalid_page(id, format!("null child pointer at {}", i + 1)));
    }
    let key_end_rel = INTERNAL_CELL_OVERHEAD + key_len;
    let key = cell.get(INTERNAL_CELL_OVERHEAD..key_end_rel).ok_or_else(|| cell_oob(id, i))?;
    Ok((PageId(child), off + 2, key))
}

/// Result of direct O(log N) binary-search routing inside a validated internal node header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InternalRoute {
    pub(crate) child_idx: usize,
    pub(crate) child: PageId,
    /// Byte offset of the 8-byte `PageId` (`4` for `child0`, else `slot[child_idx - 1] + 2`).
    pub(crate) child_off: usize,
}

/// Validated internal node header slice parameters for direct slot binary search.
#[derive(Clone, Copy)]
pub(crate) struct InternalNodeSlice<'a> {
    pub(crate) id: PageId,
    pub(crate) payload: &'a [u8],
    pub(crate) nkeys: usize,
    pub(crate) slots_end: usize,
}

/// Starting lower-bound cursor for `internal_child_from`.
#[derive(Clone, Copy)]
pub(crate) struct InternalSearchStart<'a> {
    pub(crate) start_idx: usize,
    pub(crate) child: PageId,
    pub(crate) child_off: usize,
    pub(crate) lo_key: Option<&'a [u8]>,
}

/// Binary-search `slot[start.start_idx..node.nkeys]` directly for the child covering `key`, given
/// the lower-bound child `(start.child, start.child_off)` and optional separator `start.lo_key`
/// already verified to satisfy `lo_key <= key`. Validates every probed cell (slot bounds, cell
/// bounds, null child pointer, and strict ascending order among probed separators).
pub(crate) fn internal_child_from<'a>(
    node: InternalNodeSlice<'a>,
    start: InternalSearchStart<'a>,
    key: &[u8],
) -> Result<InternalRoute> {
    let InternalNodeSlice { id, payload, nkeys, slots_end } = node;
    let InternalSearchStart { start_idx, mut child, mut child_off, mut lo_key } = start;
    let mut lo = start_idx;
    let mut hi = nkeys;
    let mut hi_key: Option<&'a [u8]> = None;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (cell_child, cell_child_off, mid_key) = internal_cell_at(id, payload, slots_end, mid)?;
        if mid_key <= key {
            if let Some(lk) = lo_key
                && mid_key <= lk
            {
                return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
            }
            lo_key = Some(mid_key);
            child = cell_child;
            child_off = cell_child_off;
            lo = mid + 1;
        } else {
            if let Some(hk) = hi_key
                && mid_key >= hk
            {
                return Err(error::invalid_page(id, format!("keys out of order at cell {mid}")));
            }
            hi_key = Some(mid_key);
            hi = mid;
        }
    }
    Ok(InternalRoute { child_idx: lo, child, child_off })
}

/// Binary-search `slot[0..nkeys]` directly for the child covering `key` (number of separators
/// `<= key`), validating every probed cell (slot bounds, cell bounds, null child pointer, and
/// strict ascending order among probed separators).
pub(crate) fn internal_child_for_header(
    id: PageId,
    payload: &[u8],
    first_child: PageId,
    nkeys: usize,
    slots_end: usize,
    key: &[u8],
) -> Result<InternalRoute> {
    internal_child_from(
        InternalNodeSlice { id, payload, nkeys, slots_end },
        InternalSearchStart { start_idx: 0, child: first_child, child_off: 4, lo_key: None },
        key,
    )
}

/// Direct O(log N) binary-search routing on an internal node payload (header + probed cells).
#[cfg(test)]
pub(crate) fn internal_child_direct(id: PageId, payload: &[u8], key: &[u8]) -> Result<(u16, InternalRoute)> {
    let (level, first_child, nkeys, slots_end) = internal_header(id, payload)?;
    let route = internal_child_for_header(id, payload, first_child, nkeys, slots_end, key)?;
    Ok((level, route))
}

fn internal_spans_into(
    id: PageId,
    payload: &[u8],
    spans: &mut Vec<InternalSpan>,
) -> Result<(u16, PageId)> {
    spans.clear();
    if payload.len() < INTERNAL_HEADER_LEN {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    let level = u16::from_le_bytes([payload[2], payload[3]]);
    let first_child = u64::from_le_bytes([
        payload[4], payload[5], payload[6], payload[7], payload[8], payload[9], payload[10], payload[11],
    ]);
    if level == 0 {
        return Err(error::invalid_page(id, "internal node with level 0"));
    }
    if nkeys == 0 {
        return Err(error::invalid_page(id, "internal node without separators"));
    }
    if first_child == 0 {
        return Err(error::invalid_page(id, "null child pointer at 0"));
    }
    let slots_end = INTERNAL_HEADER_LEN + nkeys * SLOT_LEN;
    if payload.len() < slots_end {
        return Err(error::invalid_page(id, "truncated internal header"));
    }
    let payload_fits_u32 = u32::try_from(payload.len()).is_ok();
    spans.reserve(nkeys);
    let slot_bytes = &payload[INTERNAL_HEADER_LEN..slots_end];
    let mut prev: Option<&[u8]> = None;
    for (i, slot) in slot_bytes.chunks_exact(SLOT_LEN).enumerate() {
        let off = u16::from_le_bytes([slot[0], slot[1]]) as usize;
        if off < slots_end {
            return Err(cell_oob(id, i));
        }
        let cell = payload.get(off..).ok_or_else(|| cell_oob(id, i))?;
        if cell.len() < INTERNAL_CELL_OVERHEAD {
            return Err(cell_oob(id, i));
        }
        let key_len = u16::from_le_bytes([cell[0], cell[1]]) as usize;
        let child = u64::from_le_bytes([
            cell[2], cell[3], cell[4], cell[5], cell[6], cell[7], cell[8], cell[9],
        ]);
        if child == 0 {
            // Cell i carries child i + 1 (child 0 is the header's first child).
            return Err(error::invalid_page(id, format!("null child pointer at {}", i + 1)));
        }
        let key_end_rel = INTERNAL_CELL_OVERHEAD + key_len;
        let key = cell.get(INTERNAL_CELL_OVERHEAD..key_end_rel).ok_or_else(|| cell_oob(id, i))?;
        if let Some(p) = prev
            && key <= p
        {
            return Err(error::invalid_page(id, format!("keys out of order at cell {i}")));
        }
        prev = Some(key);
        let key_start = off + INTERNAL_CELL_OVERHEAD;
        spans.push(InternalSpan {
            key_start: if payload_fits_u32 { key_start as u32 } else { span_u32(key_start, id, i)? },
            key_len: key_len as u32,
            child: PageId(child),
        });
    }
    Ok((level, PageId(first_child)))
}

pub fn internal_spans(id: PageId, payload: &[u8]) -> Result<(u16, PageId, Vec<InternalSpan>)> {
    let mut spans = Vec::new();
    let (level, first_child) = internal_spans_into(id, payload, &mut spans)?;
    Ok((level, first_child, spans))
}

/// Copy `payload` with the 8-byte internal child pointer at `child_off` patched to `id`.
#[inline]
pub(crate) fn patch_internal_child_at(payload: &[u8], child_off: usize, id: PageId) -> Vec<u8> {
    let mut out = payload.to_vec();
    out[child_off..child_off + 8].copy_from_slice(&id.0.to_le_bytes());
    out
}

/// Copy `payload` with internal child pointer `i` patched to `id`, using pre-parsed `spans`.
#[cfg(test)]
pub(crate) fn patch_internal_child(payload: &[u8], spans: &[InternalSpan], i: usize, id: PageId) -> Vec<u8> {
    let at = match i {
        0 => 4,
        _ => spans[i - 1].key_start as usize - INTERNAL_CELL_OVERHEAD + 2,
    };
    patch_internal_child_at(payload, at, id)
}
