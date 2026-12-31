use super::*;

/// Encode a slice `range` of variable-width inline entries from a [`SortedRun::Packed`] straight
/// into a single leaf page payload whose exact `total` byte length is already known.
fn encode_packed_leaf(
    key_offsets: &[u32],
    val_offsets: &[u32],
    keys: &[u8],
    vals: &[u8],
    range: std::ops::Range<usize>,
    total: usize,
    page_size: u32,
) -> Result<Vec<u8>> {
    let count = range.len();
    let cap = node_capacity(page_size);
    encode_inline_leaf(
        count,
        total,
        cap,
        range.map(|pos| {
            (
                &keys[key_offsets[pos] as usize..key_offsets[pos + 1] as usize],
                &vals[val_offsets[pos] as usize..val_offsets[pos + 1] as usize],
            )
        }),
    )
}

/// Encode a slice `range` of fixed-width entries straight into a single leaf page payload without
/// per-entry `Vec<u8>` allocations or redundant capacity checks.
fn encode_fixed_leaf(
    bytes: &[u8],
    key_len: usize,
    val_len: usize,
    stride: usize,
    range: std::ops::Range<usize>,
    page_size: u32,
) -> Result<Vec<u8>> {
    let count = range.len();
    let cell_stride = LEAF_CELL_OVERHEAD + stride;
    let entry_len = SLOT_LEN + cell_stride;
    let total = LEAF_HEADER_LEN + count * entry_len;
    let cap = node_capacity(page_size);
    if total > cap {
        return Err(PgError::internal(format!("leaf node overflow: {total} bytes exceeds capacity {cap}")));
    }
    if total > usize::from(u16::MAX) {
        return Err(PgError::internal(format!("leaf cell offset {total} exceeds u16")));
    }
    let nkeys = u16::try_from(count)
        .map_err(|_| PgError::internal(format!("leaf node has {count} entries, more than u16 allows")))?;
    let klen_u16 = u16::try_from(key_len)
        .map_err(|_| PgError::internal(format!("leaf key length {key_len} exceeds u16")))?;
    let vlen_u32 = u32::try_from(val_len)
        .map_err(|_| PgError::internal(format!("leaf value length {val_len} exceeds u32")))?;
    let klen_bytes = klen_u16.to_le_bytes();
    let vlen_bytes = vlen_u32.to_le_bytes();
    let mut out = vec![0u8; total];
    out[0..2].copy_from_slice(&nkeys.to_le_bytes());
    let mut slot_pos = LEAF_HEADER_LEN;
    let mut cell_pos = LEAF_HEADER_LEN + SLOT_LEN * count;
    let mut src_start = range.start * stride;
    for _ in 0..count {
        out[slot_pos..slot_pos + SLOT_LEN].copy_from_slice(&(cell_pos as u16).to_le_bytes());
        slot_pos += SLOT_LEN;
        out[cell_pos..cell_pos + 2].copy_from_slice(&klen_bytes);
        out[cell_pos + 2] = VTAG_INLINE;
        out[cell_pos + 3..cell_pos + 7].copy_from_slice(&vlen_bytes);
        out[cell_pos + LEAF_CELL_OVERHEAD..cell_pos + cell_stride]
            .copy_from_slice(&bytes[src_start..src_start + stride]);
        src_start += stride;
        cell_pos += cell_stride;
    }
    debug_assert_eq!(cell_pos, total);
    Ok(out)
}

/// Validate a [`SortedRun::Packed`] layout, strict ascending key order, inline size limits, and
/// partition it into balanced leaf `(range, encoded_bytes)` slices in a single linear pass.
/// Returns `Ok(None)` if any entry requires overflow/error fallback.
fn partition_packed_inline(
    key_offsets: &[u32],
    val_offsets: &[u32],
    keys: &[u8],
    vals: &[u8],
    page_size: u32,
    max_key: usize,
    max_inline: usize,
) -> Result<Option<LeafRanges>> {
    if key_offsets.len() != val_offsets.len() {
        return Err(PgError::internal("bulk build input keys are not strictly ascending"));
    }
    if key_offsets.is_empty() {
        if !keys.is_empty() || !vals.is_empty() {
            return Err(PgError::internal("bulk build input keys are not strictly ascending"));
        }
        return Ok(Some(Vec::new()));
    }
    if key_offsets[0] != 0
        || val_offsets[0] != 0
        || key_offsets[key_offsets.len() - 1] as usize != keys.len()
        || val_offsets[val_offsets.len() - 1] as usize != vals.len()
    {
        return Err(PgError::internal("bulk build input keys are not strictly ascending"));
    }
    let n = key_offsets.len() - 1;
    let cap = node_capacity(page_size);
    let fill_limit = cap * BULK_FILL_PERCENT / 100;
    let min_fill = cap / 2;
    let mut leaves: Vec<(std::ops::Range<usize>, usize)> = Vec::new();
    let mut start = 0usize;
    let mut cur_bytes = LEAF_HEADER_LEN;
    let mut prev_k_lo = 0usize;
    let mut prev_k_hi = 0usize;
    for i in 0..n {
        let k_lo = key_offsets[i] as usize;
        let k_hi = key_offsets[i + 1] as usize;
        let v_lo = val_offsets[i] as usize;
        let v_hi = val_offsets[i + 1] as usize;
        if k_lo > k_hi || v_lo > v_hi {
            return Err(PgError::internal("bulk build input keys are not strictly ascending"));
        }
        let k_len = k_hi - k_lo;
        let v_len = v_hi - v_lo;
        if i > 0 && keys[prev_k_lo..prev_k_hi] >= keys[k_lo..k_hi] {
            return Err(PgError::internal("bulk build input keys are not strictly ascending"));
        }
        prev_k_lo = k_lo;
        prev_k_hi = k_hi;
        if k_len > max_key
            || v_len > max_inline
            || k_len > usize::from(u16::MAX)
            || v_len > u32::MAX as usize
        {
            return Ok(None);
        }
        let cost = SLOT_LEN + LEAF_CELL_OVERHEAD + k_len + v_len;
        if i > start && cur_bytes + cost > fill_limit {
            leaves.push((start..i, cur_bytes));
            start = i;
            cur_bytes = LEAF_HEADER_LEN;
        }
        cur_bytes += cost;
    }
    if start < n {
        leaves.push((start..n, cur_bytes));
    }
    if leaves.len() >= 2 {
        let last_idx = leaves.len() - 1;
        if leaves[last_idx].1 < min_fill {
            let prev_start = leaves[last_idx - 1].0.start;
            let end = leaves[last_idx].0.end;
            let total_payload = (leaves[last_idx - 1].1 - LEAF_HEADER_LEN)
                + (leaves[last_idx].1 - LEAF_HEADER_LEN);
            if LEAF_HEADER_LEN + total_payload <= cap {
                leaves.pop();
                leaves[last_idx - 1] = (prev_start..end, LEAF_HEADER_LEN + total_payload);
            } else {
                let target_half = total_payload / 2;
                let mut acc = 0usize;
                let mut mid = prev_start + 1;
                let mut left_bytes = LEAF_HEADER_LEN;
                for i in prev_start..end - 1 {
                    let k_len = (key_offsets[i + 1] - key_offsets[i]) as usize;
                    let v_len = (val_offsets[i + 1] - val_offsets[i]) as usize;
                    let c = SLOT_LEN + LEAF_CELL_OVERHEAD + k_len + v_len;
                    if i > prev_start && acc + c > target_half && (end - i) >= 1 {
                        mid = i;
                        left_bytes = LEAF_HEADER_LEN + acc;
                        break;
                    }
                    acc += c;
                    mid = i + 1;
                    left_bytes = LEAF_HEADER_LEN + acc;
                }
                let right_bytes = LEAF_HEADER_LEN + (total_payload - (left_bytes - LEAF_HEADER_LEN));
                if left_bytes <= cap && right_bytes <= cap {
                    leaves[last_idx - 1] = (prev_start..mid, left_bytes);
                    leaves[last_idx] = (mid..end, right_bytes);
                }
            }
        }
    }
    Ok(Some(leaves))
}

/// Check whether `run` is strictly ascending and fits entirely in inline leaf cells (no overflow
/// values, no oversized keys) in a single linear pass. Returns `Ok(Some(()))` for inline-valid,
/// `Ok(None)` when fallback is required for overflow/limit handling, or `Err` if keys are not
/// strictly ascending.
fn validate_run_inline(page_size: u32, run: &SortedRun) -> Result<Option<()>> {
    let max_key = max_stored_key_len(page_size);
    let max_inline = max_inline_value(page_size);
    let cap = node_capacity(page_size);
    match run {
        SortedRun::Fixed { key_len, val_len, bytes } => {
            let Some(stride) = key_len.checked_add(*val_len) else {
                return Err(PgError::internal("bulk build input keys are not strictly ascending"));
            };
            if stride == 0 {
                if !bytes.is_empty() {
                    return Err(PgError::internal("bulk build input keys are not strictly ascending"));
                }
                return Ok(Some(()));
            }
            if !bytes.len().is_multiple_of(stride) {
                return Err(PgError::internal("bulk build input keys are not strictly ascending"));
            }
            let n = bytes.len() / stride;
            let mut prev_start = 0usize;
            for i in 1..n {
                let cur_start = i * stride;
                if bytes[prev_start..prev_start + *key_len] >= bytes[cur_start..cur_start + *key_len] {
                    return Err(PgError::internal("bulk build input keys are not strictly ascending"));
                }
                prev_start = cur_start;
            }
            if *key_len > max_key
                || *val_len > max_inline
                || *key_len > usize::from(u16::MAX)
                || *val_len > u32::MAX as usize
                || LEAF_HEADER_LEN + SLOT_LEN + LEAF_CELL_OVERHEAD + *key_len + *val_len > cap
            {
                return Ok(None);
            }
        }
        SortedRun::Packed { key_offsets, val_offsets, keys, vals } => {
            if key_offsets.len() != val_offsets.len() {
                return Err(PgError::internal("bulk build input keys are not strictly ascending"));
            }
            if key_offsets.is_empty() {
                if !keys.is_empty() || !vals.is_empty() {
                    return Err(PgError::internal("bulk build input keys are not strictly ascending"));
                }
                return Ok(Some(()));
            }
            if key_offsets[0] != 0
                || val_offsets[0] != 0
                || key_offsets[key_offsets.len() - 1] as usize != keys.len()
                || val_offsets[val_offsets.len() - 1] as usize != vals.len()
            {
                return Err(PgError::internal("bulk build input keys are not strictly ascending"));
            }
            let n = key_offsets.len() - 1;
            let mut prev_k_lo = 0usize;
            let mut prev_k_hi = 0usize;
            for i in 0..n {
                let k_lo = key_offsets[i] as usize;
                let k_hi = key_offsets[i + 1] as usize;
                let v_lo = val_offsets[i] as usize;
                let v_hi = val_offsets[i + 1] as usize;
                if k_lo > k_hi || v_lo > v_hi {
                    return Err(PgError::internal("bulk build input keys are not strictly ascending"));
                }
                if i > 0 && keys[prev_k_lo..prev_k_hi] >= keys[k_lo..k_hi] {
                    return Err(PgError::internal("bulk build input keys are not strictly ascending"));
                }
                prev_k_lo = k_lo;
                prev_k_hi = k_hi;
                let k_len = k_hi - k_lo;
                let v_len = v_hi - v_lo;
                if k_len > max_key
                    || v_len > max_inline
                    || k_len > usize::from(u16::MAX)
                    || v_len > u32::MAX as usize
                    || LEAF_HEADER_LEN + SLOT_LEN + LEAF_CELL_OVERHEAD + k_len + v_len > cap
                {
                    return Ok(None);
                }
            }
        }
        SortedRun::Pairs(pairs) => {
            for (i, (k, v)) in pairs.iter().enumerate() {
                if i > 0 && pairs[i - 1].0.as_slice() >= k.as_slice() {
                    return Err(PgError::internal("bulk build input keys are not strictly ascending"));
                }
                if k.len() > max_key
                    || v.len() > max_inline
                    || k.len() > usize::from(u16::MAX)
                    || v.len() > u32::MAX as usize
                    || LEAF_HEADER_LEN + SLOT_LEN + LEAF_CELL_OVERHEAD + k.len() + v.len() > cap
                {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(()))
}

/// Fast zero-`ops`-Vec path when a strictly ascending inline `SortedRun` lands inside a single
/// leaf's routing interval (e.g., inserting a table's `(relid, rowid)` rows into a shared B+tree
/// that also contains higher-prefix keys like `stats_keys` or other relations).
pub(super) fn try_apply_run_single_leaf(sink: &mut dyn PageSink, root: PageId, run: &SortedRun) -> Result<Option<PageId>> {
    let (Some(first_key), Some(last_key)) = (run.first_key(), run.last_key()) else {
        return Ok(Some(root));
    };
    // `(page_id, child_idx, child_off, is_last_child, level)`
    let mut path: Vec<(PageId, usize, usize, bool, u16)> = Vec::new();
    let mut id = root;
    let mut all_rightmost = true;
    let leaf_payload = loop {
        if path.len() >= 64 {
            return Err(error::invalid_page(id, "b-tree too deep, possible cycle"));
        }
        let page = sink.read_page(id)?;
        match page.kind {
            PageKind::Leaf => break page,
            PageKind::Internal => {
                let (level, first_child, nkeys, slots_end) = internal_header(id, &page.payload)?;
                let route = internal_child_for_header(id, &page.payload, first_child, nkeys, slots_end, first_key)?;
                if route.child_idx < nkeys {
                    let (_, _, next_sep) = internal_cell_at(id, &page.payload, slots_end, route.child_idx)?;
                    if last_key >= next_sep {
                        return Ok(None);
                    }
                }
                let is_last = route.child_idx == nkeys;
                all_rightmost &= is_last;
                path.push((id, route.child_idx, route.child_off, is_last, level));
                id = route.child;
            }
            _ => return Err(error::invalid_page(id, "expected a b-tree node")),
        }
    };
    let ps = sink.page_size();
    if validate_run_inline(ps, run)?.is_none() {
        return Ok(None);
    }
    let mut spans = Vec::new();
    leaf_spans_into(leaf_payload.id, &leaf_payload.payload, &mut spans)?;
    let append = all_rightmost
        && spans.last().is_none_or(|last| first_key > span_key(&leaf_payload.payload, last));
    let outcome = crate::btree::apply::apply_leaf_run_streaming(
        sink,
        crate::btree::apply::LeafMergeTarget {
            page: id,
            payload: &leaf_payload.payload,
            spans: &spans,
            lower: Vec::new(),
            append,
            is_root: path.is_empty(),
        },
        run,
    )?;
    drop(leaf_payload);
    let mut cur_pieces = match outcome {
        crate::btree::apply::LeafMergeOutcome::Unchanged => return Ok(Some(root)),
        crate::btree::apply::LeafMergeOutcome::Fallback => return Ok(None),
        crate::btree::apply::LeafMergeOutcome::Written(pieces) => pieces,
    };
    if path.is_empty() {
        return Ok(Some(crate::btree::apply::write_internal_pieces_bottom_up(sink, cur_pieces, 1, append)?));
    }
    let mut cur_append = append;
    let mut last_child_id = id;
    let mut top_level = 0u16;
    while let Some((parent_id, child_idx, child_off, is_last, level)) = path.pop() {
        top_level = level;
        cur_append &= is_last;
        if cur_pieces.len() == 1 {
            let new_child = cur_pieces[0].1;
            if new_child == last_child_id {
                return Ok(Some(root));
            }
            let parent_page = sink.read_page(parent_id)?;
            let patched = patch_internal_child_at(&parent_page.payload, child_off, new_child);
            drop(parent_page);
            let new_parent = sink.cow_write(parent_id, PageKind::Internal, patched)?;
            cur_pieces[0].1 = new_parent;
            last_child_id = parent_id;
        } else {
            cur_pieces = crate::btree::apply::splice_internal_child(
                sink,
                parent_id,
                child_idx,
                cur_pieces,
                cur_append,
            )?;
            last_child_id = parent_id;
        }
    }
    if cur_pieces.len() == 1 {
        return Ok(Some(cur_pieces[0].1));
    }
    let new_level = top_level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
    Ok(Some(crate::btree::apply::write_internal_pieces_bottom_up(sink, cur_pieces, new_level, cur_append)?))
}

/// Build a new tree directly from a pre-validated strictly ascending [`SortedRun`].
/// For [`SortedRun::Fixed`] and [`SortedRun::Packed`] with inline values, writes leaf payloads
/// straight from the contiguous buffers with zero per-entry heap allocations.
pub fn build_from_sorted_run(sink: &mut dyn PageSink, run: &SortedRun) -> Result<PageId> {
    if run.is_empty() {
        return Ok(PageId::NONE);
    }
    let page_size = sink.page_size();
    let max_key = max_stored_key_len(page_size);
    let max_inline = max_inline_value(page_size);
    if let SortedRun::Packed { key_offsets, val_offsets, keys, vals } = run
        && let Some(leaves) = partition_packed_inline(key_offsets, val_offsets, keys, vals, page_size, max_key, max_inline)?
    {
        if leaves.len() == 1 {
            let (range, total) = &leaves[0];
            let payload = encode_packed_leaf(key_offsets, val_offsets, keys, vals, range.clone(), *total, page_size)?;
            return sink.write_new(PageKind::Leaf, payload);
        }
        let mut builder = Builder::new(page_size);
        for (leaf, total) in leaves {
            let k_lo = key_offsets[leaf.start] as usize;
            let k_hi = key_offsets[leaf.start + 1] as usize;
            let first_key = keys[k_lo..k_hi].to_vec();
            let payload = encode_packed_leaf(key_offsets, val_offsets, keys, vals, leaf, total, page_size)?;
            let id = sink.write_new(PageKind::Leaf, payload)?;
            builder.push(sink, 1, Item::Child { key: first_key, id })?;
        }
        return builder.finish_from(sink, 1);
    }
    if !run.validate_strictly_ascending() {
        return Err(PgError::internal("bulk build input keys are not strictly ascending"));
    }
    if let SortedRun::Fixed { key_len, val_len, bytes } = run
        && *key_len <= max_key
        && *val_len <= max_inline
        && u16::try_from(*key_len).is_ok()
        && u32::try_from(*val_len).is_ok()
    {
        let stride = *key_len + *val_len;
        let entry_len = SLOT_LEN + LEAF_CELL_OVERHEAD + stride;
        let cap = node_capacity(page_size);
        let fill_limit = cap * BULK_FILL_PERCENT / 100;
        let min_fill = cap / 2;
        if LEAF_HEADER_LEN + entry_len <= fill_limit && entry_len > 0 {
            let max_per_leaf = ((cap - LEAF_HEADER_LEN) / entry_len).min(u16::MAX as usize);
            let target_per_leaf = ((fill_limit - LEAF_HEADER_LEN) / entry_len).clamp(1, max_per_leaf);
            let min_per_leaf = (min_fill.saturating_sub(LEAF_HEADER_LEN)).div_ceil(entry_len);
            let n = run.len();
            let mut builder = Builder::new(page_size);
            let mut leaves: Vec<std::ops::Range<usize>> = Vec::with_capacity(n.div_ceil(target_per_leaf));
            let mut pos = 0usize;
            while pos < n {
                let end = (pos + target_per_leaf).min(n);
                leaves.push(pos..end);
                pos = end;
            }
            if leaves.len() >= 2 {
                let last_idx = leaves.len() - 1;
                let last_len = leaves[last_idx].len();
                if last_len < min_per_leaf {
                    let prev_start = leaves[last_idx - 1].start;
                    let total = leaves[last_idx].end - prev_start;
                    if total <= max_per_leaf {
                        let end = leaves[last_idx].end;
                        leaves.pop();
                        leaves[last_idx - 1] = prev_start..end;
                    } else {
                        let mid = prev_start + total / 2;
                        let end = leaves[last_idx].end;
                        leaves[last_idx - 1] = prev_start..mid;
                        leaves[last_idx] = mid..end;
                    }
                }
            }
            if leaves.len() == 1 {
                let payload = encode_fixed_leaf(bytes, *key_len, *val_len, stride, leaves[0].clone(), page_size)?;
                return sink.write_new(PageKind::Leaf, payload);
            }
            for leaf in leaves {
                let first_key = run.key_at(leaf.start).to_vec();
                let payload = encode_fixed_leaf(bytes, *key_len, *val_len, stride, leaf, page_size)?;
                let id = sink.write_new(PageKind::Leaf, payload)?;
                builder.push(sink, 1, Item::Child { key: first_key, id })?;
            }
            return builder.finish_from(sink, 1);
        }
    }
    let mut items = (0..run.len()).map(|i| {
        let (k, v) = run.entry_at(i);
        Ok((k.to_vec(), v.to_vec()))
    });
    build_from_sorted(sink, &mut items)
}

/// Apply a strictly ascending [`SortedRun`] (all puts, no deletes) to `root`, using direct
/// bottom-up build when `root` is empty, O(height) right-edge `join_right` splice when strictly
/// past `max_key_in(root)`, direct single-leaf streaming merge when `[first, last]` lands inside
/// one leaf's routing interval, and single-walk `apply_sorted` otherwise.
pub fn apply_sorted_run(sink: &mut dyn PageSink, root: PageId, run: &SortedRun) -> Result<PageId> {
    if run.is_empty() {
        return Ok(root);
    }
    if root.is_none() {
        return build_from_sorted_run(sink, run);
    }
    let Some(first_key) = run.first_key() else {
        return Ok(root);
    };
    if run.len() >= SUBTREE_SPLICE_MIN
        && let Some(max_existing) = max_key_in(&*sink, root)?
        && first_key > max_existing.as_slice()
    {
        let (left_level, _) = tree_meta(&*sink, root)?;
        let left_ok = if left_level == 0 {
            let pg = sink.read_page(root)?;
            pg.payload.len() >= underflow_threshold(sink.page_size())
        } else {
            true
        };
        if left_ok {
            let right = build_from_sorted_run(sink, run)?;
            if right.is_none() {
                return Ok(root);
            }
            let (right_level, right_first_key) = tree_meta(&*sink, right)?;
            let right_ok = if right_level == 0 {
                let pg = sink.read_page(right)?;
                pg.payload.len() >= underflow_threshold(sink.page_size())
            } else {
                true
            };
            if right_ok {
                return join_right(sink, root, left_level, right, right_level, right_first_key);
            }
            sink.release_page(right)?;
        }
    }
    if run.len() >= SUBTREE_SPLICE_MIN
        && let Some(new_root) = try_apply_run_single_leaf(sink, root, run)?
    {
        return Ok(new_root);
    }
    if !run.validate_strictly_ascending() {
        return Err(PgError::internal("bulk build input keys are not strictly ascending"));
    }
    let ops: Vec<(&[u8], Option<&[u8]>)> = (0..run.len())
        .map(|i| {
            let (k, v) = run.entry_at(i);
            (k, Some(v))
        })
        .collect();
    check_sizes(sink.page_size(), &ops)?;
    crate::btree::apply::apply_sorted(sink, root, &ops)
}

// CONTRACT
/// Apply every operation of `batch` (ascending key order) to the tree at `root`; returns the new
/// root. `Some(v)` → `put`, `None` → `delete` (absent keys are fine). Fast paths:
/// - `root == NONE` with no deletes → `build_from_sorted` directly;
/// - large append-only batch strictly past `max(root)` → bottom-up `build_from_sorted` + O(height)
///   right-edge splice (`ADD PRIMARY KEY` / `CREATE INDEX` fast path);
/// - delete-only batch >= `ONE_WALK_MIN` → single-pass `delete_sorted`;
/// - mixed batch >= `ONE_WALK_MIN` → single-pass `apply_sorted`.
pub fn apply_batch(sink: &mut dyn PageSink, root: PageId, batch: &WriteBatch) -> Result<PageId> {
    let ops_map = batch.as_map();
    let len = ops_map.len();
    if len == 0 {
        return Ok(root);
    }
    let mut has_deletes = false;
    let mut has_puts = false;
    for v in ops_map.values() {
        if v.is_none() {
            has_deletes = true;
        } else {
            has_puts = true;
        }
        if has_deletes && has_puts {
            break;
        }
    }
    if root.is_none() && !has_deletes {
        let mut items = ops_map.iter().map(|(k, v)| -> Result<(Vec<u8>, Vec<u8>)> {
            match v {
                Some(v) => Ok((k.clone(), v.clone())),
                // Unreachable: `has_deletes` was false. Refuse rather than drop the delete.
                None => Err(PgError::internal("bulk build fast path received a delete")),
            }
        });
        return build_from_sorted(sink, &mut items);
    }
    if !root.is_none() && len >= ONE_WALK_MIN && !has_puts {
        let keys: Vec<&[u8]> = ops_map.keys().map(Vec::as_slice).collect();
        return Ok(delete_sorted(sink, root, &keys)?.0);
    }
    if !root.is_none() && len >= SUBTREE_SPLICE_MIN && !has_deletes
        && let Some(spliced) = try_splice_right_batch(sink, root, batch)?
    {
        return Ok(spliced);
    }
    // Many operations are applied page by page in one tree walk.
    if !root.is_none() && len >= ONE_WALK_MIN {
        if len <= STACK_OPS_MAX {
            let mut stack_ops: [(&[u8], Option<&[u8]>); STACK_OPS_MAX] = [(&[], None); STACK_OPS_MAX];
            for (slot, (k, v)) in stack_ops.iter_mut().zip(batch.iter()) {
                *slot = (k, v);
            }
            let ops = &stack_ops[..len];
            check_sizes(sink.page_size(), ops)?;
            return crate::btree::apply::apply_sorted(sink, root, ops);
        }
        let ops: Vec<(&[u8], Option<&[u8]>)> = batch.iter().collect();
        check_sizes(sink.page_size(), &ops)?;
        return crate::btree::apply::apply_sorted(sink, root, &ops);
    }
    let mut root = root;
    // Deletes next to each other are made together.
    let mut gone: Vec<&[u8]> = Vec::new();
    for (key, value) in batch.iter() {
        match value {
            None => gone.push(key),
            Some(v) => {
                if !gone.is_empty() {
                    root = delete_sorted(sink, root, &gone)?.0;
                    gone.clear();
                }
                root = put(sink, root, key, v)?.root;
            }
        }
    }
    Ok(delete_sorted(sink, root, &gone)?.0)
}
