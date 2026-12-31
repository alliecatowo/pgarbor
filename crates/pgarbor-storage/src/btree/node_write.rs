use super::*;

/// Borrowed entry for zero-allocation packed leaf encoding.
#[derive(Clone, Copy)]
pub(crate) enum RawLeafItem<'a> {
    /// Inline `(key, value)` to encode with `VTAG_INLINE`.
    Inline(&'a [u8], &'a [u8]),
    /// Already-encoded contiguous cell bytes copied verbatim from a validated leaf payload.
    RawCell(&'a [u8]),
}

/// Encode a leaf payload directly from borrowed `RawLeafItem`s whose exact entry `count` and
/// encoded `total` byte length are already known. Output is byte-for-byte identical to
/// `LeafNode::encode`. Never panics on invalid lengths.
pub(crate) fn encode_raw_leaf<'a>(
    count: usize,
    total: usize,
    cap: usize,
    items: impl Iterator<Item = RawLeafItem<'a>>,
) -> Result<Vec<u8>> {
    if total > cap {
        return Err(PgError::internal(format!("leaf node overflow: {total} bytes exceeds capacity {cap}")));
    }
    if total > usize::from(u16::MAX) {
        return Err(PgError::internal(format!("leaf cell offset {total} exceeds u16")));
    }
    let nkeys = u16::try_from(count)
        .map_err(|_| PgError::internal(format!("leaf node has {count} entries, more than u16 allows")))?;
    let mut out = vec![0u8; total];
    out[0..2].copy_from_slice(&nkeys.to_le_bytes());
    // level bytes [2..4] are already 0.
    let mut slot_pos = LEAF_HEADER_LEN;
    let mut cell_pos = LEAF_HEADER_LEN + SLOT_LEN * count;
    let mut written = 0usize;
    for item in items {
        if written >= count {
            return Err(PgError::internal("raw leaf encoder received more items than declared"));
        }
        let off = u16::try_from(cell_pos)
            .map_err(|_| PgError::internal(format!("leaf cell offset {cell_pos} exceeds u16")))?;
        out[slot_pos..slot_pos + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
        slot_pos += SLOT_LEN;
        match item {
            RawLeafItem::Inline(k, v) => {
                let klen = u16::try_from(k.len())
                    .map_err(|_| PgError::internal(format!("leaf key length {} exceeds u16", k.len())))?;
                let vlen = u32::try_from(v.len())
                    .map_err(|_| PgError::internal(format!("leaf value length {} exceeds u32", v.len())))?;
                let end = cell_pos
                    .checked_add(LEAF_CELL_OVERHEAD)
                    .and_then(|x| x.checked_add(k.len()))
                    .and_then(|x| x.checked_add(v.len()))
                    .ok_or_else(|| PgError::internal("leaf cell length overflow"))?;
                if end > total {
                    return Err(PgError::internal("raw leaf encoder exceeded declared total length"));
                }
                out[cell_pos..cell_pos + 2].copy_from_slice(&klen.to_le_bytes());
                out[cell_pos + 2] = VTAG_INLINE;
                out[cell_pos + 3..cell_pos + 7].copy_from_slice(&vlen.to_le_bytes());
                let k_start = cell_pos + LEAF_CELL_OVERHEAD;
                let v_start = k_start + k.len();
                out[k_start..v_start].copy_from_slice(k);
                out[v_start..end].copy_from_slice(v);
                cell_pos = end;
            }
            RawLeafItem::RawCell(bytes) => {
                let end = cell_pos
                    .checked_add(bytes.len())
                    .ok_or_else(|| PgError::internal("leaf raw cell length overflow"))?;
                if end > total {
                    return Err(PgError::internal("raw leaf encoder exceeded declared total length"));
                }
                out[cell_pos..end].copy_from_slice(bytes);
                cell_pos = end;
            }
        }
        written += 1;
    }
    if written != count || cell_pos != total {
        return Err(PgError::internal("raw leaf encoder length mismatch"));
    }
    Ok(out)
}

/// Encode a leaf payload directly from borrowed `(key, inline_value)` slices whose exact entry
/// `count` and encoded `total` byte length are already known.
pub(crate) fn encode_inline_leaf<'a>(
    count: usize,
    total: usize,
    cap: usize,
    items: impl Iterator<Item = (&'a [u8], &'a [u8])>,
) -> Result<Vec<u8>> {
    if total > cap {
        return Err(PgError::internal(format!("leaf node overflow: {total} bytes exceeds capacity {cap}")));
    }
    if total > usize::from(u16::MAX) {
        return Err(PgError::internal(format!("leaf cell offset {total} exceeds u16")));
    }
    let nkeys = u16::try_from(count)
        .map_err(|_| PgError::internal(format!("leaf node has {count} entries, more than u16 allows")))?;
    let mut out = vec![0u8; total];
    out[0..2].copy_from_slice(&nkeys.to_le_bytes());
    let mut slot_pos = LEAF_HEADER_LEN;
    let mut cell_pos = LEAF_HEADER_LEN + SLOT_LEN * count;
    let mut written = 0usize;
    for (k, v) in items {
        if written >= count {
            return Err(PgError::internal("inline leaf encoder received more items than declared"));
        }
        let off = u16::try_from(cell_pos)
            .map_err(|_| PgError::internal(format!("leaf cell offset {cell_pos} exceeds u16")))?;
        out[slot_pos..slot_pos + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
        slot_pos += SLOT_LEN;
        let klen = u16::try_from(k.len())
            .map_err(|_| PgError::internal(format!("leaf key length {} exceeds u16", k.len())))?;
        let vlen = u32::try_from(v.len())
            .map_err(|_| PgError::internal(format!("leaf value length {} exceeds u32", v.len())))?;
        let end = cell_pos
            .checked_add(LEAF_CELL_OVERHEAD)
            .and_then(|x| x.checked_add(k.len()))
            .and_then(|x| x.checked_add(v.len()))
            .ok_or_else(|| PgError::internal("leaf cell length overflow"))?;
        if end > total {
            return Err(PgError::internal("inline leaf encoder exceeded declared total length"));
        }
        out[cell_pos..cell_pos + 2].copy_from_slice(&klen.to_le_bytes());
        out[cell_pos + 2] = VTAG_INLINE;
        out[cell_pos + 3..cell_pos + 7].copy_from_slice(&vlen.to_le_bytes());
        let k_start = cell_pos + LEAF_CELL_OVERHEAD;
        let v_start = k_start + k.len();
        out[k_start..v_start].copy_from_slice(k);
        out[v_start..end].copy_from_slice(v);
        cell_pos = end;
        written += 1;
    }
    if written != count || cell_pos != total {
        return Err(PgError::internal("inline leaf encoder length mismatch"));
    }
    Ok(out)
}

/// Apply sorted inline-only `ops` directly to a packed leaf payload without decoding unchanged
/// entries. Returns:
/// - `Some(None)` when `ops` makes no changes;
/// - `Some(Some(payload))` when the updated leaf fits in `[min_len, cap]` with no overflow pages;
/// - `None` to fall back to the full owned `apply_leaf` path (overflow, non-packed, split, empty,
///   or underflow).
pub(crate) fn leaf_apply_ops_raw(
    payload: &[u8],
    spans: &[LeafSpan],
    ops: &[(&[u8], Option<&[u8]>)],
    max_inline: usize,
    min_len: usize,
    cap: usize,
) -> Option<Option<Vec<u8>>> {
    let n = spans.len();
    let slots_end = LEAF_HEADER_LEN + n * SLOT_LEN;
    let mut ends = slots_end;
    let mut op_idx = 0usize;
    let mut changed = false;
    let mut new_count = 0usize;
    let mut new_cell_bytes = 0usize;

    // Pass 1: verify cells are packed contiguously in slot order, match against sorted `ops`,
    // and compute final entry count and encoded byte length with zero allocations.
    for s in spans {
        if s.key_start as usize != ends + LEAF_CELL_OVERHEAD {
            return None;
        }
        let cell_start = ends;
        let cell_end = s.val_start as usize
            + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        let key = span_key(payload, s);

        while op_idx < ops.len() && ops[op_idx].0 < key {
            let (op_k, op_v) = ops[op_idx];
            if let Some(val) = op_v {
                if val.len() > max_inline {
                    return None;
                }
                new_count += 1;
                new_cell_bytes += LEAF_CELL_OVERHEAD + op_k.len() + val.len();
                changed = true;
            }
            op_idx += 1;
        }

        if op_idx < ops.len() && ops[op_idx].0 == key {
            let (op_k, op_v) = ops[op_idx];
            op_idx += 1;
            match (s.vtag, op_v) {
                (VTAG_INLINE, Some(val)) if val.len() <= max_inline => {
                    let old_val = &payload[s.val_start as usize..s.val_start as usize + s.vlen as usize];
                    new_count += 1;
                    if old_val == val {
                        new_cell_bytes += cell_end - cell_start;
                    } else {
                        new_cell_bytes += LEAF_CELL_OVERHEAD + op_k.len() + val.len();
                        changed = true;
                    }
                }
                (VTAG_INLINE, None) => {
                    changed = true;
                }
                // Overflow replacement/deletion or new overflow value falls back.
                _ => return None,
            }
        } else {
            new_count += 1;
            new_cell_bytes += cell_end - cell_start;
        }
        ends = cell_end;
    }
    if ends != payload.len() {
        return None;
    }
    while op_idx < ops.len() {
        let (op_k, op_v) = ops[op_idx];
        if let Some(val) = op_v {
            if val.len() > max_inline {
                return None;
            }
            new_count += 1;
            new_cell_bytes += LEAF_CELL_OVERHEAD + op_k.len() + val.len();
            changed = true;
        }
        op_idx += 1;
    }

    if !changed {
        return Some(None);
    }
    if new_count == 0 || new_count > usize::from(u16::MAX) {
        return None;
    }
    let new_slots_end = LEAF_HEADER_LEN + new_count * SLOT_LEN;
    let total = new_slots_end + new_cell_bytes;
    if total > cap || total > usize::from(u16::MAX) || total < min_len {
        return None;
    }

    // Pass 2: copy contiguous runs of untouched raw cells in single memcpys and emit only changed
    // inline cells into one exact allocation.
    let mut out = Vec::with_capacity(total);
    let new_count_u16 = u16::try_from(new_count).ok()?;
    out.extend_from_slice(&new_count_u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.resize(new_slots_end, 0);

    let mut out_slot = 0usize;
    let mut op_idx = 0usize;
    let mut run_start: Option<usize> = None;
    let mut run_end: usize = 0;

    let flush_run = |out: &mut Vec<u8>, run_start: &mut Option<usize>, run_end: usize| {
        if let Some(rs) = run_start.take() {
            out.extend_from_slice(&payload[rs..run_end]);
        }
    };
    let write_slot = |out: &mut Vec<u8>, slot_idx: &mut usize, off: usize| -> Option<()> {
        let slot_at = LEAF_HEADER_LEN + *slot_idx * SLOT_LEN;
        let off_u16 = u16::try_from(off).ok()?;
        out[slot_at..slot_at + SLOT_LEN].copy_from_slice(&off_u16.to_le_bytes());
        *slot_idx += 1;
        Some(())
    };
    let write_inline = |out: &mut Vec<u8>, slot_idx: &mut usize, k: &[u8], v: &[u8]| -> Option<()> {
        let off = out.len();
        let klen_u16 = u16::try_from(k.len()).ok()?;
        let vlen_u32 = u32::try_from(v.len()).ok()?;
        write_slot(out, slot_idx, off)?;
        out.extend_from_slice(&klen_u16.to_le_bytes());
        out.push(VTAG_INLINE);
        out.extend_from_slice(&vlen_u32.to_le_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(v);
        Some(())
    };
    // Current logical write cursor in `out` (accounting for an un-flushed untouched run).
    let mut out_cursor = new_slots_end;

    for s in spans {
        let cell_start = s.key_start as usize - LEAF_CELL_OVERHEAD;
        let cell_end = s.val_start as usize
            + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        let key = span_key(payload, s);

        while op_idx < ops.len() && ops[op_idx].0 < key {
            let (op_k, op_v) = ops[op_idx];
            if let Some(val) = op_v {
                flush_run(&mut out, &mut run_start, run_end);
                write_inline(&mut out, &mut out_slot, op_k, val)?;
                out_cursor = out.len();
            }
            op_idx += 1;
        }
        if op_idx < ops.len() && ops[op_idx].0 == key {
            let (op_k, op_v) = ops[op_idx];
            op_idx += 1;
            if let Some(val) = op_v {
                let old_val = &payload[s.val_start as usize..s.val_start as usize + s.vlen as usize];
                if old_val == val {
                    write_slot(&mut out, &mut out_slot, out_cursor)?;
                    if run_start.is_none() {
                        run_start = Some(cell_start);
                    }
                    run_end = cell_end;
                    out_cursor += cell_end - cell_start;
                } else {
                    flush_run(&mut out, &mut run_start, run_end);
                    write_inline(&mut out, &mut out_slot, op_k, val)?;
                    out_cursor = out.len();
                }
            } else {
                flush_run(&mut out, &mut run_start, run_end);
                out_cursor = out.len();
            }
        } else {
            write_slot(&mut out, &mut out_slot, out_cursor)?;
            if run_start.is_none() {
                run_start = Some(cell_start);
            }
            run_end = cell_end;
            out_cursor += cell_end - cell_start;
        }
    }
    flush_run(&mut out, &mut run_start, run_end);
    while op_idx < ops.len() {
        let (op_k, op_v) = ops[op_idx];
        if let Some(val) = op_v {
            write_inline(&mut out, &mut out_slot, op_k, val)?;
        }
        op_idx += 1;
    }

    debug_assert_eq!(out_slot, new_count);
    debug_assert_eq!(out.len(), total);
    Some(Some(out))
}

pub(super) fn cell_oob(id: PageId, i: usize) -> PgError {
    error::invalid_page(id, format!("cell {i} out of bounds"))
}

/// Span offsets are stored as u32; a payload offset that does not fit is reported as corruption.
pub(super) fn span_u32(v: usize, id: PageId, i: usize) -> Result<u32> {
    u32::try_from(v).map_err(|_| cell_oob(id, i))
}

/// A leaf payload with cell `i` removed (`replace`) and/or `add` put at position `i`, copied from
/// the old bytes without decoding the entries. `spans` are those of `payload`. `None` when the
/// cells do not lie one after another in slot order (as `LeafNode::encode` writes them) or the
/// result does not fit; the caller then goes through the owned node.
pub(crate) fn leaf_splice(
    payload: &[u8],
    spans: &[LeafSpan],
    i: usize,
    replace: bool,
    add: Option<(&[u8], &LeafValue)>,
    cap: usize,
) -> Option<Vec<u8>> {
    // Fast path for same-size inline replacement: clone the payload once and overwrite only the
    // value bytes without checking/shifting slots or re-encoding cells.
    if replace
        && let Some((key, LeafValue::Inline(v))) = add
        && let Some(s) = spans.get(i)
        && s.vtag == VTAG_INLINE
        && s.vlen as usize == v.len()
        && s.key_len as usize == key.len()
        && span_key(payload, s) == key
    {
        let start = s.val_start as usize;
        let end = start + v.len();
        if end <= payload.len() && payload.len() <= cap {
            let mut out = payload.to_vec();
            out[start..end].copy_from_slice(v);
            return Some(out);
        }
    }
    let n = spans.len();
    let slots_end = LEAF_HEADER_LEN + n * SLOT_LEN;
    let mut ends: usize = slots_end;
    // Start of cell `i` and of the first cell kept after it.
    let (mut cut, mut resume) = (None, None);
    for (at, s) in spans.iter().enumerate() {
        if s.key_start as usize != ends + LEAF_CELL_OVERHEAD {
            return None;
        }
        if at == i {
            cut = Some(ends);
        }
        if at == i + usize::from(replace) {
            resume = Some(ends);
        }
        ends = s.val_start as usize + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
    }
    let cut = cut.unwrap_or(ends);
    let resume = resume.unwrap_or(ends);
    if i > n || (replace && i == n) || ends != payload.len() {
        return None;
    }
    let added = match add {
        None => 0,
        Some((key, value)) => LEAF_CELL_OVERHEAD + key.len() + value.stored_len(),
    };
    let count = n - usize::from(replace) + usize::from(add.is_some());
    let new_slots_end = LEAF_HEADER_LEN + count * SLOT_LEN;
    let total = new_slots_end + (cut - slots_end) + added + (ends - resume);
    if total > cap || total > usize::from(u16::MAX) {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(total);
    out.extend_from_slice(&u16::try_from(count).ok()?.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    let slot = |at: usize, out: &mut Vec<u8>| -> Option<()> {
        out.extend_from_slice(&u16::try_from(at).ok()?.to_le_bytes());
        Some(())
    };
    let start = |at: usize| spans[at].key_start as usize - LEAF_CELL_OVERHEAD;
    for at in 0..i {
        slot(start(at) - slots_end + new_slots_end, &mut out)?;
    }
    let new_cut = new_slots_end + (cut - slots_end);
    if add.is_some() {
        slot(new_cut, &mut out)?;
    }
    for at in i + usize::from(replace)..n {
        slot(start(at) - resume + new_cut + added, &mut out)?;
    }
    out.extend_from_slice(&payload[slots_end..cut]);
    if let Some((key, value)) = add {
        out.extend_from_slice(&u16::try_from(key.len()).ok()?.to_le_bytes());
        match value {
            LeafValue::Inline(v) => {
                out.push(VTAG_INLINE);
                out.extend_from_slice(&u32::try_from(v.len()).ok()?.to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(v);
            }
            LeafValue::Overflow { first, len } => {
                if first.is_none() {
                    return None;
                }
                out.push(VTAG_OVERFLOW);
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(&first.0.to_le_bytes());
            }
        }
    }
    out.extend_from_slice(&payload[resume..]);
    debug_assert_eq!(out.len(), total);
    Some(out)
}

// CONTRACT
/// Borrowed value reference from a leaf view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafValueRef<'a> {
    Inline(&'a [u8]),
    Overflow { first: PageId, len: u32 },
}

// CONTRACT
/// Zero-copy validated view over a leaf payload (read path).
#[derive(Clone, Debug)]
pub struct LeafView<'a> {
    payload: &'a [u8],
    spans: Vec<LeafSpan>,
}

impl<'a> LeafView<'a> {
    pub fn parse(id: PageId, payload: &'a [u8]) -> Result<LeafView<'a>> {
        Ok(LeafView { payload, spans: leaf_spans(id, payload)? })
    }
    /// Build from spans previously produced by `leaf_spans` on the same payload.
    pub fn from_spans(payload: &'a [u8], spans: Vec<LeafSpan>) -> LeafView<'a> {
        LeafView { payload, spans }
    }
    pub fn len(&self) -> usize {
        self.spans.len()
    }
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
    pub fn spans(&self) -> &[LeafSpan] {
        &self.spans
    }
    pub fn key(&self, i: usize) -> &'a [u8] {
        span_key(self.payload, &self.spans[i])
    }
    pub fn value(&self, i: usize) -> LeafValueRef<'a> {
        span_value(self.payload, &self.spans[i])
    }
    pub fn search(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        self.spans.binary_search_by(|s| span_key(self.payload, s).cmp(key))
    }
    pub fn to_owned_node(&self) -> LeafNode {
        LeafNode {
            entries: (0..self.len())
                .map(|i| LeafEntry {
                    key: self.key(i).to_vec(),
                    value: match self.value(i) {
                        LeafValueRef::Inline(v) => LeafValue::Inline(v.to_vec()),
                        LeafValueRef::Overflow { first, len } => LeafValue::Overflow { first, len },
                    },
                })
                .collect(),
        }
    }
}

/// Key bytes of a validated leaf span.
pub fn span_key<'a>(payload: &'a [u8], s: &LeafSpan) -> &'a [u8] {
    &payload[s.key_start as usize..(s.key_start + s.key_len) as usize]
}

/// Value of a validated leaf span.
pub fn span_value<'a>(payload: &'a [u8], s: &LeafSpan) -> LeafValueRef<'a> {
    let start = s.val_start as usize;
    if s.vtag == VTAG_OVERFLOW {
        let mut b = [0u8; 8];
        b.copy_from_slice(&payload[start..start + 8]);
        LeafValueRef::Overflow { first: PageId(u64::from_le_bytes(b)), len: s.vlen }
    } else {
        LeafValueRef::Inline(&payload[start..start + s.vlen as usize])
    }
}

/// Key bytes of a validated internal span.
pub fn internal_span_key<'a>(payload: &'a [u8], s: &InternalSpan) -> &'a [u8] {
    &payload[s.key_start as usize..(s.key_start + s.key_len) as usize]
}

// CONTRACT
/// Zero-copy validated view over an internal payload.
#[derive(Clone, Debug)]
pub struct InternalView<'a> {
    payload: &'a [u8],
    level: u16,
    first_child: PageId,
    spans: Vec<InternalSpan>,
}

impl<'a> InternalView<'a> {
    pub fn parse(id: PageId, payload: &'a [u8]) -> Result<InternalView<'a>> {
        let (level, first_child, spans) = internal_spans(id, payload)?;
        Ok(InternalView { payload, level, first_child, spans })
    }
    pub fn level(&self) -> u16 {
        self.level
    }
    /// Number of separator keys.
    pub fn len(&self) -> usize {
        self.spans.len()
    }
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
    pub fn num_children(&self) -> usize {
        self.spans.len() + 1
    }
    pub fn key(&self, i: usize) -> &'a [u8] {
        internal_span_key(self.payload, &self.spans[i])
    }
    pub fn child(&self, i: usize) -> PageId {
        if i == 0 { self.first_child } else { self.spans[i - 1].child }
    }
    /// Child index for `key` (number of separators `<= key`).
    pub fn child_index(&self, key: &[u8]) -> usize {
        self.spans.partition_point(|s| internal_span_key(self.payload, s) <= key)
    }
    pub fn children(&self) -> Vec<PageId> {
        (0..self.num_children()).map(|i| self.child(i)).collect()
    }
    /// The payload with child `i` pointing at `id`; nothing else changes.
    pub(crate) fn with_child(&self, i: usize, id: PageId) -> Vec<u8> {
        let mut out = self.payload.to_vec();
        // Child 0 is in the header; child `i` is in cell `i - 1`, before its key.
        let at = match i {
            0 => 4,
            _ => self.spans[i - 1].key_start as usize - INTERNAL_CELL_OVERHEAD + 2,
        };
        out[at..at + 8].copy_from_slice(&id.0.to_le_bytes());
        out
    }
    pub fn to_owned_node(&self) -> InternalNode {
        InternalNode {
            level: self.level,
            first_child: self.first_child,
            entries: (0..self.len()).map(|i| InternalEntry { key: self.key(i).to_vec(), child: self.child(i + 1) }).collect(),
        }
    }
}
