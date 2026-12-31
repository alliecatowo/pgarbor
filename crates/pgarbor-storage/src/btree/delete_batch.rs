use super::*;

/// Compact a validated leaf payload retaining only the indices in `kept`, zero `LeafEntry` clones.
pub(super) fn compact_leaf_payload(payload: &[u8], spans: &[LeafSpan], kept: &[usize]) -> Result<Vec<u8>> {
    let nkeys = u16::try_from(kept.len())
        .map_err(|_| PgError::internal(format!("leaf node has {} entries", kept.len())))?;
    let slots_end = LEAF_HEADER_LEN + kept.len() * SLOT_LEN;
    let mut total = slots_end;
    for &i in kept {
        let s = &spans[i];
        let vbytes = if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        total += LEAF_CELL_OVERHEAD + s.key_len as usize + vbytes;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&nkeys.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.resize(slots_end, 0);
    for (slot_idx, &i) in kept.iter().enumerate() {
        let s = &spans[i];
        let cell_at = out.len();
        let off = u16::try_from(cell_at)
            .map_err(|_| PgError::internal(format!("leaf cell offset {cell_at} exceeds u16")))?;
        let slot = LEAF_HEADER_LEN + slot_idx * SLOT_LEN;
        out[slot..slot + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
        let cell_start = s.key_start as usize - LEAF_CELL_OVERHEAD;
        let vbytes = if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        let cell_end = s.val_start as usize + vbytes;
        out.extend_from_slice(&payload[cell_start..cell_end]);
    }
    debug_assert_eq!(out.len(), total);
    Ok(out)
}

pub(super) fn release_span_overflow(sink: &mut dyn PageSink, payload: &[u8], span: &LeafSpan) -> Result<()> {
    if let LeafValueRef::Overflow { first, len } = span_value(payload, span) {
        release_overflow(sink, first, len)?;
    }
    Ok(())
}

/// Apply sorted delete keys to a single leaf using zero-copy span filtering.
fn del_leaf_batch(
    sink: &mut dyn PageSink,
    page: PageId,
    payload: &[u8],
    lower: Vec<u8>,
    keys: &[&[u8]],
    removed: &mut u64,
) -> Result<Option<DelOutcome>> {
    let spans = leaf_spans(page, payload)?;
    let n = spans.len();
    if n == 0 {
        return Ok(None);
    }
    let first_key = span_key(payload, &spans[0]);
    let last_key = span_key(payload, &spans[n - 1]);
    // Skip quickly if all keys fall strictly outside this leaf's span.
    if keys.last().is_some_and(|k| *k < first_key) || keys.first().is_some_and(|k| *k > last_key) {
        return Ok(None);
    }
    let mut kept = Vec::with_capacity(n);
    let mut gone_overflow: Vec<(PageId, u32)> = Vec::new();
    let mut deleted = 0u64;
    let mut j = keys.partition_point(|k| *k < first_key);
    for (i, span) in spans.iter().enumerate() {
        let entry_key = span_key(payload, span);
        while j < keys.len() && keys[j] < entry_key {
            j += 1;
        }
        if j < keys.len() && keys[j] == entry_key {
            deleted += 1;
            if let LeafValueRef::Overflow { first, len } = span_value(payload, span) {
                gone_overflow.push((first, len));
            }
            j += 1;
        } else {
            kept.push(i);
        }
    }
    if deleted == 0 {
        return Ok(None);
    }
    for (first, len) in gone_overflow {
        release_overflow(sink, first, len)?;
    }
    *removed += deleted;
    if kept.is_empty() {
        return Ok(Some(DelOutcome::Empty(vec![page])));
    }
    let new_payload = compact_leaf_payload(payload, &spans, &kept)?;
    if new_payload.len() >= underflow_threshold(sink.page_size()) {
        let nid = sink.cow_write(page, PageKind::Leaf, new_payload)?;
        return Ok(Some(DelOutcome::Written(nid)));
    }
    Ok(Some(DelOutcome::Small(DelContent {
        lower,
        cells: DelCells::RawLeaf(page, new_payload),
        old: vec![page],
    })))
}

/// Single-pass recursive delete for strictly ascending `keys`: every affected internal node and
/// leaf is read, rewritten, and rebalanced at most once.
pub(super) fn del_batch_rec(
    sink: &mut dyn PageSink,
    page: PageId,
    lower: Vec<u8>,
    expect_level: Option<u16>,
    mut keys: &[&[u8]],
    depth: usize,
    removed: &mut u64,
) -> Result<Option<DelOutcome>> {
    if keys.is_empty() {
        return Ok(None);
    }
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    let pg = sink.read_page(page)?;
    if pg.kind != PageKind::Internal {
        if pg.kind != PageKind::Leaf {
            return Err(error::invalid_page(page, "expected a b-tree leaf"));
        }
        if expect_level.is_some_and(|e| e != 0) {
            return Err(error::invalid_page(page, format!("b-tree node has level 0, expected {:?}", expect_level)));
        }
        return del_leaf_batch(sink, page, &pg.payload, lower, keys, removed);
    }
    let view = InternalView::parse(pg.id, &pg.payload)?;
    let level = view.level();
    if expect_level.is_some_and(|e| e != level) {
        return Err(error::invalid_page(
            page,
            format!("b-tree node has level {level}, expected {:?}", expect_level),
        ));
    }
    let child_level = level
        .checked_sub(1)
        .ok_or_else(|| error::invalid_page(page, "internal node with level 0"))?;
    let count = view.num_children();
    let mut slots: Vec<DelSlot> = Vec::with_capacity(count);
    let mut changed = false;
    for i in 0..count {
        let child_id = view.child(i);
        let child_lower = if i == 0 { lower.clone() } else { view.key(i - 1).to_vec() };
        let here = if i + 1 < count {
            let sep = view.key(i);
            keys.partition_point(|k| *k < sep)
        } else {
            keys.len()
        };
        let (mine, rest) = keys.split_at(here);
        keys = rest;
        let out = if mine.is_empty() {
            None
        } else {
            del_batch_rec(sink, child_id, child_lower.clone(), Some(child_level), mine, depth + 1, removed)?
        };
        match out {
            None => slots.push(DelSlot::Kept((child_lower, child_id))),
            Some(DelOutcome::Written(nid)) => {
                if nid != child_id {
                    changed = true;
                }
                slots.push(DelSlot::Kept((child_lower, nid)));
            }
            Some(DelOutcome::Empty(old_pages)) => {
                changed = true;
                for old_id in old_pages {
                    sink.release_page(old_id)?;
                }
            }
            Some(DelOutcome::Small(content)) => {
                changed = true;
                slots.push(DelSlot::Changed(content));
            }
        }
        if changed {
            join_small_del(sink, &mut slots, child_level)?;
        }
    }
    if !changed {
        return Ok(None);
    }
    finish_internal_slots(sink, page, level, lower, slots)
}

pub(super) fn finish_internal_slots(
    sink: &mut dyn PageSink,
    page: PageId,
    level: u16,
    lower: Vec<u8>,
    mut slots: Vec<DelSlot>,
) -> Result<Option<DelOutcome>> {
    if slots.is_empty() {
        return Ok(Some(DelOutcome::Empty(vec![page])));
    }
    if slots.len() == 1 {
        let mut only = match slots.pop() {
            Some(DelSlot::Changed(c)) => c,
            Some(DelSlot::Kept(piece)) => open_del_piece(sink, piece)?,
            None => return Err(error::corrupt("b-tree node lost its children")),
        };
        only.old.push(page);
        only.lower = lower;
        return Ok(Some(DelOutcome::Small(only)));
    }
    let mut pieces = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            DelSlot::Kept(piece) => pieces.push(piece),
            DelSlot::Changed(content) => pieces.append(&mut write_del_content(sink, content)?),
        }
    }
    if pieces.len() == 1 {
        let mut only = open_del_piece(sink, pieces.remove(0))?;
        only.old.push(page);
        only.lower = lower;
        return Ok(Some(DelOutcome::Small(only)));
    }
    let content = DelContent { lower, cells: DelCells::Internal(level, pieces), old: vec![page] };
    if content.is_small(sink.page_size()) {
        return Ok(Some(DelOutcome::Small(content)));
    }
    let written = write_del_content(sink, content)?;
    if written.len() == 1 {
        return Ok(Some(DelOutcome::Written(written[0].1)));
    }
    let next_level = level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
    Ok(Some(DelOutcome::Small(DelContent {
        lower: Vec::new(),
        cells: DelCells::Internal(next_level, written),
        old: Vec::new(),
    })))
}

pub(super) fn finalize_root(sink: &mut dyn PageSink, out: DelOutcome) -> Result<PageId> {
    let mut content = match out {
        DelOutcome::Empty(old) => {
            for p in old {
                sink.release_page(p)?;
            }
            return Ok(PageId::NONE);
        }
        DelOutcome::Written(id) => return Ok(id),
        DelOutcome::Small(c) => c,
    };
    for _ in 0..MAX_DEPTH {
        if let DelCells::Internal(_, children) = &content.cells
            && let [(_, child)] = children.as_slice()
        {
            let child = *child;
            for p in content.old {
                sink.release_page(p)?;
            }
            content = open_del_piece(sink, (Vec::new(), child))?;
            if let DelCells::Internal(_, children) = &content.cells
                && children.len() < 2
            {
                continue;
            }
            return Ok(child);
        }
        let level = content.level();
        let mut pieces = write_del_content(sink, content)?;
        if pieces.len() <= 1 {
            return Ok(pieces.pop().map_or(PageId::NONE, |p| p.1));
        }
        let next_level = level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
        content = DelContent {
            lower: Vec::new(),
            cells: DelCells::Internal(next_level, pieces),
            old: Vec::new(),
        };
    }
    Err(error::corrupt("b-tree too deep, possible cycle"))
}

pub(super) fn open_del_piece(sink: &mut dyn PageSink, (lower, page): Piece) -> Result<DelContent> {
    let pg = sink.read_page(page)?;
    let node = decode_node(&pg)?;
    let cells = match node {
        Node::Leaf(leaf) => DelCells::Leaf(leaf.entries),
        Node::Internal(n) => {
            let mut children = Vec::with_capacity(n.entries.len() + 1);
            children.push((Vec::new(), n.first_child));
            children.extend(n.entries.into_iter().map(|e| (e.key, e.child)));
            DelCells::Internal(n.level, children)
        }
    };
    Ok(DelContent { lower, cells, old: vec![page] })
}

pub(super) fn decode_raw_leaf(content: &mut DelContent) -> Result<()> {
    if let DelCells::RawLeaf(id, payload) = &content.cells {
        let entries = LeafView::parse(*id, payload)?.to_owned_node().entries;
        content.cells = DelCells::Leaf(entries);
    }
    Ok(())
}

pub(super) fn join_small_del(sink: &mut dyn PageSink, slots: &mut Vec<DelSlot>, level: u16) -> Result<()> {
    let ps = sink.page_size();
    let is_small = |slot: &DelSlot| match slot {
        DelSlot::Kept(_) => false,
        DelSlot::Changed(c) => c.level() < level || c.is_small(ps),
    };
    while let [.., a, b] = slots.as_slice()
        && (is_small(a) || is_small(b))
    {
        let (Some(b), Some(a)) = (slots.pop(), slots.pop()) else { break };
        let mut open_slot = |slot: DelSlot| match slot {
            DelSlot::Kept(piece) => open_del_piece(sink, piece),
            DelSlot::Changed(content) => Ok(content),
        };
        let (a, b) = (open_slot(a)?, open_slot(b)?);
        slots.push(DelSlot::Changed(join_del(sink, a, b)?));
    }
    Ok(())
}

fn join_del(sink: &mut dyn PageSink, mut a: DelContent, mut b: DelContent) -> Result<DelContent> {
    let missing = || error::corrupt("b-tree internal node without children");
    let (la, lb) = (a.level(), b.level());
    if la > lb {
        let DelCells::Internal(_, children) = &mut a.cells else { return Err(missing()) };
        let mut last = children.pop().ok_or_else(missing)?;
        if children.is_empty() {
            last.0.clone_from(&a.lower);
        }
        let below = open_del_piece(sink, last)?;
        let joined = join_del(sink, below, b)?;
        children.append(&mut write_del_content(sink, joined)?);
        return Ok(a);
    }
    if lb > la {
        let DelCells::Internal(_, children) = &mut b.cells else { return Err(missing()) };
        if children.is_empty() {
            return Err(missing());
        }
        let mut first = children.remove(0);
        first.0.clone_from(&b.lower);
        let below = open_del_piece(sink, first)?;
        let joined = join_del(sink, a, below)?;
        b.lower.clone_from(&joined.lower);
        let mut pieces = write_del_content(sink, joined)?;
        pieces.append(children);
        *children = pieces;
        return Ok(b);
    }
    decode_raw_leaf(&mut a)?;
    decode_raw_leaf(&mut b)?;
    match (&mut a.cells, b.cells) {
        (DelCells::Leaf(x), DelCells::Leaf(mut y)) => x.append(&mut y),
        (DelCells::Internal(_, x), DelCells::Internal(_, mut y)) => {
            if let Some(first) = y.first_mut() {
                first.0 = b.lower;
            }
            x.append(&mut y);
        }
        _ => return Err(missing()),
    }
    a.old.append(&mut b.old);
    Ok(a)
}
