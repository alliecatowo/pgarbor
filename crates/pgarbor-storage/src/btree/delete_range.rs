use super::*;

pub(super) fn write_del_content(sink: &mut dyn PageSink, content: DelContent) -> Result<Vec<Piece>> {
    let ps = sink.page_size();
    let DelContent { mut lower, cells, mut old } = content;
    old.reverse();
    let mut pieces = Vec::new();
    match cells {
        DelCells::RawLeaf(_, payload) => {
            let page = old.pop().unwrap_or(PageId::NONE);
            let id = if page.is_none() {
                sink.write_new(PageKind::Leaf, payload)?
            } else {
                sink.cow_write(page, PageKind::Leaf, payload)?
            };
            pieces.push((std::mem::take(&mut lower), id));
        }
        DelCells::Leaf(entries) => {
            let sizes: Vec<usize> = entries.iter().map(LeafEntry::encoded_len).collect();
            let runs = cut_runs(&sizes, LEAF_HEADER_LEN, ps, 0);
            let mut rest = entries.into_iter();
            for (i, run) in runs.into_iter().enumerate() {
                let entries: Vec<LeafEntry> = rest.by_ref().take(run.len()).collect();
                if i > 0 {
                    lower = entries.first().map(|e| e.key.clone()).unwrap_or_default();
                }
                let page = old.pop().unwrap_or(PageId::NONE);
                let id = write_node(sink, page, &Node::Leaf(LeafNode { entries }))?;
                pieces.push((std::mem::take(&mut lower), id));
            }
        }
        DelCells::Internal(level, children) => {
            let sizes: Vec<usize> = children.iter().skip(1).map(separator_len).collect();
            let runs = cut_runs(&sizes, INTERNAL_HEADER_LEN, ps, 1);
            let mut rest = children.into_iter();
            for (i, run) in runs.into_iter().enumerate() {
                let Some((key, first_child)) = rest.next() else { break };
                if i > 0 {
                    lower = key;
                }
                let entries = rest
                    .by_ref()
                    .take(run.len())
                    .map(|(key, child)| InternalEntry { key, child })
                    .collect();
                let page = old.pop().unwrap_or(PageId::NONE);
                let id = write_node(sink, page, &Node::Internal(InternalNode { level, first_child, entries }))?;
                pieces.push((std::mem::take(&mut lower), id));
            }
        }
    }
    for page in old {
        sink.release_page(page)?;
    }
    Ok(pieces)
}

fn cut_runs(sizes: &[usize], header: usize, page_size: u32, skip: usize) -> Vec<Range<usize>> {
    let cap = node_capacity(page_size);
    let n = sizes.len();
    let total: usize = sizes.iter().sum();
    if header + total <= cap {
        if n == 0 && skip == 0 {
            return Vec::new();
        }
        return std::iter::once(0..n).collect();
    }
    let full = cap * crate::btree::bulk::BULK_FILL_PERCENT / 100;
    let target = header + total.div_ceil(total.div_ceil(full - header).max(2));
    let least = 1 + skip;
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    while start < n {
        let (mut end, mut size) = (start, header);
        while end < n && size + sizes[end] <= cap && (end < start + least || size < target) {
            size += sizes[end];
            end += 1;
        }
        if skip == 1 && end + 1 == n && end > start + 1 {
            end -= 1;
        }
        end = end.max(start + 1);
        runs.push(start..end);
        start = end + skip;
    }
    if let [.., before, last] = runs.as_slice()
        && header + sizes[last.clone()].iter().sum::<usize>() < underflow_threshold(page_size)
    {
        let (from, to) = (before.start, last.end);
        if let Some(at) = pick_split(&sizes[from..to], header, cap, skip, &|_| true) {
            let len = runs.len();
            runs[len - 2] = from..from + at;
            runs[len - 1] = from + at + skip..to;
        }
    }
    runs
}

/// Returns `true` when key range `[node_lo, node_hi)` lies completely inside `(lower, upper)`.
fn fully_covered(
    node_lo: Option<&[u8]>,
    node_hi: Option<&[u8]>,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> bool {
    let lo_ok = match (lower, node_lo) {
        (Bound::Unbounded, _) => true,
        (Bound::Included(l), Some(nlo)) => nlo >= l,
        (Bound::Excluded(l), Some(nlo)) => nlo > l,
        (_, None) => false,
    };
    let hi_ok = match (upper, node_hi) {
        (Bound::Unbounded, _) => true,
        (Bound::Included(u), Some(nhi)) | (Bound::Excluded(u), Some(nhi)) => nhi <= u,
        (_, None) => false,
    };
    lo_ok && hi_ok
}

/// Returns `true` when key range `[node_lo, node_hi)` cannot contain any key in `(lower, upper)`.
fn range_disjoint(
    node_lo: Option<&[u8]>,
    node_hi: Option<&[u8]>,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> bool {
    let below = match (lower, node_hi) {
        (Bound::Included(l), Some(nhi)) | (Bound::Excluded(l), Some(nhi)) => nhi <= l,
        _ => false,
    };
    let above = match (upper, node_lo) {
        (Bound::Included(u), Some(nlo)) => nlo > u,
        (Bound::Excluded(u), Some(nlo)) => nlo >= u,
        _ => false,
    };
    below || above
}

fn in_bounds(key: &[u8], lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> bool {
    let lo_ok = match lower {
        Bound::Unbounded => true,
        Bound::Included(l) => key >= l,
        Bound::Excluded(l) => key > l,
    };
    let hi_ok = match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => key <= u,
        Bound::Excluded(u) => key < u,
    };
    lo_ok && hi_ok
}

/// Drop an entire subtree whose keys are all inside the delete range, counting entries and
/// releasing overflow chains and pages without decoding or rewriting intermediate nodes.
fn drop_subtree(sink: &mut dyn PageSink, page: PageId, depth: usize, removed: &mut u64) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    let pg = sink.read_page(page)?;
    match pg.kind {
        PageKind::Leaf => {
            let spans = leaf_spans(page, &pg.payload)?;
            *removed += spans.len() as u64;
            let mut overflow = Vec::new();
            for s in &spans {
                if let LeafValueRef::Overflow { first, len } = span_value(&pg.payload, s) {
                    overflow.push((first, len));
                }
            }
            drop(pg);
            for (first, len) in overflow {
                release_overflow(sink, first, len)?;
            }
            sink.release_page(page)
        }
        PageKind::Internal => {
            let view = InternalView::parse(page, &pg.payload)?;
            let children: Vec<PageId> = (0..view.num_children()).map(|i| view.child(i)).collect();
            drop(pg);
            for child in children {
                drop_subtree(sink, child, depth + 1, removed)?;
            }
            sink.release_page(page)
        }
        _ => Err(error::invalid_page(page, "expected a b-tree node")),
    }
}

/// Inclusive/exclusive key bounds for a range delete traversal.
#[derive(Clone, Copy)]
pub(super) struct KeyRange<'a> {
    pub(super) lower: Bound<&'a [u8]>,
    pub(super) upper: Bound<&'a [u8]>,
}

/// Per-node routing bounds and depth for `del_range_rec`.
pub(super) struct DelNodeCtx<'a> {
    pub(super) page: PageId,
    pub(super) lower_key: Vec<u8>,
    pub(super) node_lo: Option<&'a [u8]>,
    pub(super) node_hi: Option<&'a [u8]>,
    pub(super) depth: usize,
}

/// Single-pass subtree-dropping recursive range delete.
pub(super) fn del_range_rec(
    sink: &mut dyn PageSink,
    ctx: DelNodeCtx<'_>,
    range: KeyRange<'_>,
    removed: &mut u64,
) -> Result<Option<DelOutcome>> {
    let DelNodeCtx { page, lower_key, node_lo, node_hi, depth } = ctx;
    let KeyRange { lower, upper } = range;
    if range_disjoint(node_lo, node_hi, lower, upper) {
        return Ok(None);
    }
    if fully_covered(node_lo, node_hi, lower, upper) {
        drop_subtree(sink, page, depth, removed)?;
        return Ok(Some(DelOutcome::Empty(Vec::new())));
    }
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    let pg = sink.read_page(page)?;
    if pg.kind != PageKind::Internal {
        if pg.kind != PageKind::Leaf {
            return Err(error::invalid_page(page, "expected a b-tree leaf"));
        }
        let spans = leaf_spans(page, &pg.payload)?;
        if spans.is_empty() {
            return Ok(None);
        }
        let mut kept = Vec::with_capacity(spans.len());
        let mut deleted = 0u64;
        for (i, s) in spans.iter().enumerate() {
            let k = span_key(&pg.payload, s);
            if in_bounds(k, lower, upper) {
                deleted += 1;
            } else {
                kept.push(i);
            }
        }
        if deleted == 0 {
            return Ok(None);
        }
        for s in &spans {
            if in_bounds(span_key(&pg.payload, s), lower, upper) {
                release_span_overflow(sink, &pg.payload, s)?;
            }
        }
        *removed += deleted;
        if kept.is_empty() {
            return Ok(Some(DelOutcome::Empty(vec![page])));
        }
        let new_payload = compact_leaf_payload(&pg.payload, &spans, &kept)?;
        if new_payload.len() >= underflow_threshold(sink.page_size()) {
            let nid = sink.cow_write(page, PageKind::Leaf, new_payload)?;
            return Ok(Some(DelOutcome::Written(nid)));
        }
        return Ok(Some(DelOutcome::Small(DelContent {
            lower: lower_key,
            cells: DelCells::RawLeaf(page, new_payload),
            old: vec![page],
        })));
    }
    let view = InternalView::parse(page, &pg.payload)?;
    let level = view.level();
    let child_level = level
        .checked_sub(1)
        .ok_or_else(|| error::invalid_page(page, "internal node with level 0"))?;
    let count = view.num_children();
    let mut slots: Vec<DelSlot> = Vec::with_capacity(count);
    let mut changed = false;
    for i in 0..count {
        let child_id = view.child(i);
        let clo = if i == 0 { node_lo } else { Some(view.key(i - 1)) };
        let chi = if i + 1 < count { Some(view.key(i)) } else { node_hi };
        let child_lower = if i == 0 { lower_key.clone() } else { view.key(i - 1).to_vec() };
        let out = if range_disjoint(clo, chi, lower, upper) {
            None
        } else {
            let _ = child_level;
            del_range_rec(
                sink,
                DelNodeCtx {
                    page: child_id,
                    lower_key: child_lower.clone(),
                    node_lo: clo,
                    node_hi: chi,
                    depth: depth + 1,
                },
                range,
                removed,
            )?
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
    finish_internal_slots(sink, page, level, lower_key, slots)
}

/// Pick the split index. Entries have encoded sizes `sizes`; `skip` is 0 for leaves (the entry at
/// the boundary goes right) and 1 for internal nodes (the entry at the boundary moves up).
/// Left side = `sizes[..s]`, right side = `sizes[s+skip..]`; both plus `header` must fit `cap` and
/// be non-empty. `key_ok(s)` filters candidates by the separator that would be installed in the
/// parent. Minimizes the byte imbalance; ties go to the smaller index.
pub(crate) fn pick_split(sizes: &[usize], header: usize, cap: usize, skip: usize, key_ok: &dyn Fn(usize) -> bool) -> Option<usize> {
    let n = sizes.len();
    let total: usize = sizes.iter().sum();
    let mut best: Option<(usize, usize)> = None; // (diff, s)
    let mut pre = 0usize;
    for s in 1..n {
        pre += sizes[s - 1];
        if s + skip >= n {
            break;
        }
        let left = header + pre;
        let right = header + total - pre - if skip == 1 { sizes[s] } else { 0 };
        if left > cap || right > cap || !key_ok(s) {
            continue;
        }
        let diff = left.abs_diff(right);
        if best.is_none_or(|(d, _)| diff < d) {
            best = Some((diff, s));
        }
    }
    best.map(|(_, s)| s)
}

/// Rebalance the underflowing (or empty) child `i` (page `cp`, decoded and modified node `cn`,
/// not yet written) of `parent` against a sibling. Updates `parent` in place; the caller writes it.
pub(super) fn rebalance(sink: &mut dyn PageSink, parent: &mut InternalNode, i: usize, cp: PageId, cn: Node) -> Result<()> {
    let ps = sink.page_size();
    let cap = node_capacity(ps);
    let si = if i > 0 { i - 1 } else { i + 1 };
    if si >= parent.num_children() {
        return Err(error::corrupt("b-tree internal node has a single child while rebalancing"));
    }
    let sp = parent.child_at(si);
    let sib = {
        let pg = sink.read_page(sp)?;
        decode_node(&pg)?
    };
    let child_is_left = i == 0;
    let li = i.min(si); // index of the left child of the pair; separator is parent.entries[li]
    let (lp, rp, ln, rn) = if child_is_left { (cp, sp, cn, sib) } else { (sp, cp, sib, cn) };
    let sep_key = parent.entries[li].key.clone();
    // Largest separator the parent can absorb in place of the current one.
    let allowed = sep_key.len() + cap.saturating_sub(parent.encoded_len());
    match (ln, rn) {
        (Node::Leaf(l), Node::Leaf(r)) => {
            let merged_len = l.encoded_len() + r.encoded_len() - LEAF_HEADER_LEN;
            let l_len = l.entries.len();
            let mut all: Vec<LeafEntry> = l.entries;
            all.extend(r.entries);
            if merged_len <= cap {
                let nid = write_node(sink, lp, &Node::Leaf(LeafNode { entries: all }))?;
                sink.release_page(rp)?;
                parent.set_child(li, nid);
                parent.entries.remove(li);
                return Ok(());
            }
            let sizes: Vec<usize> = all.iter().map(LeafEntry::encoded_len).collect();
            let split = pick_split(&sizes, LEAF_HEADER_LEN, cap, 0, &|s| all[s].key.len() <= allowed);
            match split {
                Some(s) => {
                    let right = all.split_off(s);
                    let new_sep = right[0].key.clone();
                    let lid = write_node(sink, lp, &Node::Leaf(LeafNode { entries: all }))?;
                    let rid = write_node(sink, rp, &Node::Leaf(LeafNode { entries: right }))?;
                    parent.set_child(li, lid);
                    parent.set_child(li + 1, rid);
                    parent.entries[li].key = new_sep;
                }
                None => {
                    // The parent cannot take a longer separator: write the (non-empty) child alone.
                    let (node, page, idx) = if child_is_left {
                        all.truncate(l_len);
                        (LeafNode { entries: all }, lp, li)
                    } else {
                        (LeafNode { entries: all.split_off(l_len) }, rp, li + 1)
                    };
                    let nid = write_node(sink, page, &Node::Leaf(node))?;
                    parent.set_child(idx, nid);
                }
            }
            Ok(())
        }
        (Node::Internal(l), Node::Internal(r)) if l.level == r.level => {
            let level = l.level;
            let sep_entry = InternalEntry { key: sep_key, child: r.first_child };
            let merged_len = l.encoded_len() + (r.encoded_len() - INTERNAL_HEADER_LEN) + sep_entry.encoded_len();
            let l_len = l.entries.len();
            let r_len = r.entries.len();
            let l_first = l.first_child;
            let mut all: Vec<InternalEntry> = l.entries;
            all.push(sep_entry);
            all.extend(r.entries);
            if merged_len <= cap {
                let node = InternalNode { level, first_child: l_first, entries: all };
                let nid = write_node(sink, lp, &Node::Internal(node))?;
                sink.release_page(rp)?;
                parent.set_child(li, nid);
                parent.entries.remove(li);
                return Ok(());
            }
            let sizes: Vec<usize> = all.iter().map(InternalEntry::encoded_len).collect();
            let split = pick_split(&sizes, INTERNAL_HEADER_LEN, cap, 1, &|m| all[m].key.len() <= allowed);
            match split {
                Some(m) => {
                    let mut right_entries = all.split_off(m);
                    let up = right_entries.remove(0);
                    let left = InternalNode { level, first_child: l_first, entries: all };
                    let right = InternalNode { level, first_child: up.child, entries: right_entries };
                    let lid = write_node(sink, lp, &Node::Internal(left))?;
                    let rid = write_node(sink, rp, &Node::Internal(right))?;
                    parent.set_child(li, lid);
                    parent.set_child(li + 1, rid);
                    parent.entries[li].key = up.key;
                }
                None => {
                    let child_entries = if child_is_left { l_len } else { r_len };
                    if child_entries == 0 {
                        return Err(PgError::internal(
                            "b-tree delete cannot rebalance an empty internal node: separator would overflow its parent",
                        ));
                    }
                    let (node, page, idx) = if child_is_left {
                        all.truncate(l_len);
                        (InternalNode { level, first_child: l_first, entries: all }, lp, li)
                    } else {
                        // all = L.entries ++ [sep(R.first_child)] ++ R.entries
                        let mut tail = all.split_off(l_len);
                        let sep = tail.remove(0);
                        (InternalNode { level, first_child: sep.child, entries: tail }, rp, li + 1)
                    };
                    let nid = write_node(sink, page, &Node::Internal(node))?;
                    parent.set_child(idx, nid);
                }
            }
            Ok(())
        }
        _ => Err(error::invalid_page(sp, "sibling b-tree node has a different kind or level")),
    }
}
