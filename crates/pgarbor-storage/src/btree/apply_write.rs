//! Node rewriting, joining, splitting, and cut helpers for `apply_sorted`.

use super::*;

/// The cells of the node at `page`.
pub(super) fn open(sink: &mut dyn PageSink, (lower, page): Piece) -> Result<Content> {
    let node = {
        let page = sink.read_page(page)?;
        decode_node(&page)?
    };
    let cells = match node {
        Node::Leaf(leaf) => Cells::Leaf(leaf.entries),
        Node::Internal(n) => {
            let mut children = vec![(Vec::new(), n.first_child)];
            children.extend(n.entries.into_iter().map(|e| (e.key, e.child)));
            Cells::Internal(n.level, children)
        }
    };
    Ok(Content { lower, cells, old: vec![page], append: false })
}

pub(super) struct NodePos {
    page: PageId,
    lower: Vec<u8>,
    expect_level: Option<u16>,
    rightmost: bool,
    depth: usize,
}

pub(super) fn page_ref_root(page: PageId, expect_level: Option<u16>, rightmost: bool, depth: usize) -> NodePos {
    NodePos { page, lower: Vec::new(), expect_level, rightmost, depth }
}

/// The new cells of the node at `pos.page`, or `None` when it stays as it is. They can be of a lower
/// level than the node was, when only one child is left.
pub(super) fn apply_node(
    sink: &mut dyn PageSink,
    pos: NodePos,
    mut ops: &[Op],
    scratch: &mut ApplyScratch,
) -> Result<Option<Content>> {
    let NodePos { page, lower, expect_level, rightmost, depth } = pos;
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    // Fast zero-decode leaf path: merge inline ops straight into packed leaf page(s) without
    // calling `decode_node` or allocating per-entry `LeafEntry`/`Vec<u8>`.
    {
        let page_ref = sink.read_page(page)?;
        if page_ref.kind == PageKind::Leaf {
            if expect_level.is_some_and(|expected| expected != 0) {
                return Err(error::invalid_page(page, "b-tree node has level 0 where another was expected"));
            }
            let mut spans = std::mem::take(&mut scratch.leaf);
            leaf_spans_into(page_ref.id, &page_ref.payload, &mut spans)?;
            let append = rightmost
                && spans
                    .last()
                    .is_none_or(|last| ops.first().is_some_and(|op| op.0 > span_key(&page_ref.payload, last)));
            let outcome = apply_leaf_ops_streaming(
                sink,
                LeafMergeTarget {
                    page,
                    payload: &page_ref.payload,
                    spans: &spans,
                    lower: lower.clone(),
                    append,
                    is_root: depth == 0,
                },
                ops,
            )?;
            scratch.leaf = spans;
            match outcome {
                LeafMergeOutcome::Unchanged => return Ok(None),
                LeafMergeOutcome::Written(pieces) => {
                    return Ok(Some(Content { lower, cells: Cells::Ready(pieces), old: Vec::new(), append }));
                }
                LeafMergeOutcome::Fallback => {}
            }
        }
    }
    let content = open(sink, (lower, page))?;
    let level = content.level();
    if expect_level.is_some_and(|expected| expected != level) {
        return Err(error::invalid_page(page, format!("b-tree node has level {level} where another was expected")));
    }
    let Content { lower, cells, old, .. } = content;
    let children = match cells {
        Cells::Leaf(entries) => {
            let append = rightmost && entries.last().is_none_or(|last| ops.first().is_some_and(|op| op.0 > last.key.as_slice()));
            let Some(entries) = apply_leaf(sink, entries, ops)? else { return Ok(None) };
            return Ok(Some(Content { lower, cells: Cells::Leaf(entries), old, append }));
        }
        Cells::Internal(_, children) => children,
        Cells::Ready(pieces) => {
            return Ok(Some(Content { lower, cells: Cells::Ready(pieces), old, append: false }));
        }
    };
    let child_level = level.checked_sub(1).ok_or_else(|| error::invalid_page(page, "internal node with level 0"))?;
    let count = children.len();
    let mut slots: Vec<Slot> = Vec::with_capacity(count);
    let mut changed = false;
    let mut append = false;
    let mut children = children.into_iter().enumerate().peekable();
    while let Some((i, mut child)) = children.next() {
        if i == 0 {
            child.0.clone_from(&lower);
        }
        let here = match children.peek() {
            Some((_, next)) => ops.partition_point(|op| op.0 < next.0.as_slice()),
            None => ops.len(),
        };
        let (mine, rest) = ops.split_at(here);
        ops = rest;
        let new = if mine.is_empty() {
            None
        } else {
            let last = rightmost && i + 1 == count;
            apply_node(
                sink,
                NodePos {
                    page: child.1,
                    lower: child.0.clone(),
                    expect_level: Some(child_level),
                    rightmost: last,
                    depth: depth + 1,
                },
                mine,
                scratch,
            )?
        };
        let slot = match new {
            None => Slot::Kept(child),
            Some(new) => {
                changed = true;
                append = new.append;
                if new.is_empty() {
                    for page in new.old {
                        sink.release_page(page)?;
                    }
                    continue;
                }
                Slot::Changed(new)
            }
        };
        slots.push(slot);
        join_small(sink, &mut slots, child_level, scratch)?;
    }
    if !changed {
        return Ok(None);
    }
    // One child left: its cells stand for this node too, and join a neighbor of this node.
    if slots.len() == 1 {
        let mut only = match slots.pop() {
            Some(Slot::Changed(content)) => content,
            Some(Slot::Kept(piece)) => open(sink, piece)?,
            None => return Err(error::corrupt("b-tree node lost its children")),
        };
        if let Cells::Ready(pieces) = only.cells {
            if pieces.len() == 1 {
                let Some((_, p)) = pieces.into_iter().next() else {
                    return Err(error::corrupt("b-tree node lost its children"));
                };
                only = open(sink, (lower, p))?;
                only.old.extend(old);
                return Ok(Some(only));
            }
            return Ok(Some(Content { lower, cells: Cells::Internal(1, pieces), old, append: only.append }));
        }
        only.old.extend(old);
        only.lower = lower;
        return Ok(Some(only));
    }
    let mut pieces = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            Slot::Kept(piece) => pieces.push(piece),
            Slot::Changed(content) => pieces.append(&mut write(sink, content, scratch)?),
        }
    }
    Ok(Some(Content { lower, cells: Cells::Internal(level, pieces), old, append }))
}

/// Joins the last two slots while one of them cannot be a node at `level` by itself.
fn join_small(sink: &mut dyn PageSink, slots: &mut Vec<Slot>, level: u16, scratch: &mut ApplyScratch) -> Result<()> {
    let ps = sink.page_size();
    let small = |slot: &Slot| match slot {
        Slot::Kept(_) => false,
        Slot::Changed(c) => c.level() < level || c.is_small(ps),
    };
    while let [.., a, b] = slots.as_slice()
        && (small(a) || small(b))
    {
        let (Some(b), Some(a)) = (slots.pop(), slots.pop()) else { break };
        let mut content = |slot| match slot {
            Slot::Kept(piece) => open(sink, piece),
            Slot::Changed(content) => Ok(content),
        };
        let (a, b) = (content(a)?, content(b)?);
        slots.push(Slot::Changed(join(sink, a, b, scratch)?));
    }
    Ok(())
}

/// Convert `Cells::Ready` into `Cells::Leaf` (1 piece) or `Cells::Internal(1, ..)` (2+ pieces)
/// when joining against an internal node at level >= 1.
fn expand_ready_for_internal(sink: &mut dyn PageSink, mut content: Content) -> Result<Content> {
    if let Cells::Ready(mut pieces) = content.cells {
        if pieces.len() == 1 {
            let Some((_, p)) = pieces.pop() else {
                return Err(error::corrupt("b-tree node lost its children"));
            };
            let mut leaf = open(sink, (content.lower, p))?;
            leaf.old.extend(content.old);
            leaf.append = content.append;
            return Ok(leaf);
        }
        content.cells = Cells::Internal(1, pieces);
    }
    Ok(content)
}

/// The cells of `a` and of `b`, which comes after it, at the higher of their levels.
fn join(sink: &mut dyn PageSink, mut a: Content, mut b: Content, scratch: &mut ApplyScratch) -> Result<Content> {
    let missing = || error::corrupt("b-tree internal node without children");
    // Joining level-0 `Cells::Ready` slices keeps level 0 without touching untouched leaves.
    if matches!(a.cells, Cells::Ready(_)) || matches!(b.cells, Cells::Ready(_)) {
        if a.level() > 0 {
            b = expand_ready_for_internal(sink, b)?;
        } else if b.level() > 0 {
            a = expand_ready_for_internal(sink, a)?;
        } else {
            return match (a.cells, b.cells) {
                (Cells::Ready(mut left), Cells::Leaf(right)) => {
                    let Some(last) = left.pop() else {
                        return Ok(Content { lower: a.lower, cells: Cells::Leaf(right), old: a.old, append: b.append });
                    };
                    let last_c = open(sink, last)?;
                    let right_c = Content { lower: b.lower, cells: Cells::Leaf(right), old: b.old, append: b.append };
                    let joined = join(sink, last_c, right_c, scratch)?;
                    left.append(&mut write(sink, joined, scratch)?);
                    Ok(Content { lower: a.lower, cells: Cells::Ready(left), old: a.old, append: b.append })
                }
                (Cells::Leaf(left), Cells::Ready(mut right)) => {
                    if right.is_empty() {
                        return Ok(Content { lower: a.lower, cells: Cells::Leaf(left), old: a.old, append: b.append });
                    }
                    let mut first = right.remove(0);
                    first.0 = b.lower;
                    let left_c = Content { lower: a.lower, cells: Cells::Leaf(left), old: a.old, append: a.append };
                    let first_c = open(sink, first)?;
                    let joined = join(sink, left_c, first_c, scratch)?;
                    let mut out = write(sink, joined, scratch)?;
                    let lower = out.first().map(|p| p.0.clone()).unwrap_or_default();
                    out.append(&mut right);
                    Ok(Content { lower, cells: Cells::Ready(out), old: b.old, append: b.append })
                }
                (Cells::Ready(mut left), Cells::Ready(mut right)) => {
                    let Some(last) = left.pop() else {
                        return Ok(Content { lower: a.lower, cells: Cells::Ready(right), old: b.old, append: b.append });
                    };
                    if right.is_empty() {
                        left.push(last);
                        return Ok(Content { lower: a.lower, cells: Cells::Ready(left), old: a.old, append: b.append });
                    }
                    let mut first = right.remove(0);
                    first.0 = b.lower;
                    let last_c = open(sink, last)?;
                    let first_c = open(sink, first)?;
                    let joined = join(sink, last_c, first_c, scratch)?;
                    left.append(&mut write(sink, joined, scratch)?);
                    left.append(&mut right);
                    Ok(Content { lower: a.lower, cells: Cells::Ready(left), old: a.old, append: b.append })
                }
                _ => Err(missing()),
            };
        }
    }
    let (la, lb) = (a.level(), b.level());
    if la > lb {
        // `b` goes down the right edge of `a`.
        let Cells::Internal(_, children) = &mut a.cells else { return Err(missing()) };
        let mut last = children.pop().ok_or_else(missing)?;
        if children.is_empty() {
            last.0.clone_from(&a.lower);
        }
        let below = open(sink, last)?;
        let joined = join(sink, below, b, scratch)?;
        children.append(&mut write(sink, joined, scratch)?);
        a.append = false;
        return Ok(a);
    }
    if lb > la {
        // `a` goes down the left edge of `b`.
        let Cells::Internal(_, children) = &mut b.cells else { return Err(missing()) };
        if children.is_empty() {
            return Err(missing());
        }
        let mut first = children.remove(0);
        first.0.clone_from(&b.lower);
        let below = open(sink, first)?;
        let joined = join(sink, a, below, scratch)?;
        b.lower.clone_from(&joined.lower);
        let mut pieces = write(sink, joined, scratch)?;
        pieces.append(children);
        *children = pieces;
        b.append = false;
        return Ok(b);
    }
    match (&mut a.cells, b.cells) {
        (Cells::Leaf(x), Cells::Leaf(mut y)) => x.append(&mut y),
        (Cells::Internal(_, x), Cells::Internal(_, mut y)) => {
            if let Some(first) = y.first_mut() {
                first.0 = b.lower;
            }
            x.append(&mut y);
        }
        _ => return Err(missing()),
    }
    a.old.append(&mut b.old);
    a.append = b.append;
    Ok(a)
}

/// The entries of a leaf after `ops`, or `None` when they change nothing.
fn apply_leaf(sink: &mut dyn PageSink, old: Vec<LeafEntry>, ops: &[Op]) -> Result<Option<Vec<LeafEntry>>> {
    let max_inline = max_inline_value(sink.page_size());
    let mut entries = Vec::with_capacity(old.len() + ops.len());
    let mut old = old.into_iter().peekable();
    let mut changed = false;
    for &(key, value) in ops {
        while let Some(entry) = old.next_if(|e| e.key.as_slice() < key) {
            entries.push(entry);
        }
        if let Some(entry) = old.next_if(|e| e.key.as_slice() == key) {
            if let (LeafValue::Inline(a), Some(b)) = (&entry.value, value)
                && a.as_slice() == b
            {
                entries.push(entry);
                continue;
            }
            if let LeafValue::Overflow { first, len } = entry.value {
                release_overflow(sink, first, len)?;
            }
            changed = true;
        }
        if let Some(value) = value {
            let value = if value.len() > max_inline {
                LeafValue::Overflow { first: write_overflow(sink, value)?, len: value.len() as u32 }
            } else {
                LeafValue::Inline(value.to_vec())
            };
            entries.push(LeafEntry { key: key.to_vec(), value });
            changed = true;
        }
    }
    entries.extend(old);
    Ok(changed.then_some(entries))
}

/// Writes the cells as one or more nodes in the places of the old ones.
pub(super) fn write(sink: &mut dyn PageSink, content: Content, scratch: &mut ApplyScratch) -> Result<Vec<Piece>> {
    let ps = sink.page_size();
    let Content { mut lower, cells, mut old, append } = content;
    // The first page is taken first.
    old.reverse();
    let mut pieces = Vec::new();
    match cells {
        Cells::Leaf(entries) => {
            scratch.sizes.clear();
            scratch.sizes.extend(entries.iter().map(LeafEntry::encoded_len));
            cut_into(&scratch.sizes, LEAF_HEADER_LEN, ps, 0, append, &mut scratch.runs);
            let mut rest = entries.into_iter();
            for (i, run) in scratch.runs.iter().cloned().enumerate() {
                let entries: Vec<LeafEntry> = rest.by_ref().take(run.len()).collect();
                if i > 0 {
                    lower = entries.first().map(|e| e.key.clone()).unwrap_or_default();
                }
                let page = old.pop().unwrap_or(PageId::NONE);
                let id = write_node(sink, page, &Node::Leaf(LeafNode { entries }))?;
                pieces.push((std::mem::take(&mut lower), id));
            }
        }
        Cells::Internal(level, children) => {
            scratch.sizes.clear();
            scratch.sizes.extend(children.iter().skip(1).map(separator_len));
            cut_into(&scratch.sizes, INTERNAL_HEADER_LEN, ps, 1, append, &mut scratch.runs);
            let mut rest = children.into_iter();
            for (i, run) in scratch.runs.iter().cloned().enumerate() {
                let Some((key, first_child)) = rest.next() else { break };
                // The key between two nodes moves up: its child starts the second one.
                if i > 0 {
                    lower = key;
                }
                let entries = rest.by_ref().take(run.len()).map(|(key, child)| InternalEntry { key, child }).collect();
                let page = old.pop().unwrap_or(PageId::NONE);
                let id = write_node(sink, page, &Node::Internal(InternalNode { level, first_child, entries }))?;
                pieces.push((std::mem::take(&mut lower), id));
            }
        }
        Cells::Ready(ready) => {
            pieces = ready;
        }
    }
    for page in old {
        sink.release_page(page)?;
    }
    Ok(pieces)
}

/// The runs of cells that each become one node, written into `runs`. `skip` cells between two runs
/// go to the parent. `pack_left` fills each node but the last, for keys that are added at the end
/// of the tree.
fn cut_into(sizes: &[usize], header: usize, page_size: u32, skip: usize, pack_left: bool, runs: &mut Vec<Range<usize>>) {
    runs.clear();
    let cap = node_capacity(page_size);
    let n = sizes.len();
    let total: usize = sizes.iter().sum();
    if header + total <= cap {
        if n == 0 && skip == 0 {
            return;
        }
        runs.push(0..n);
        return;
    }
    let full = cap * crate::btree::bulk::BULK_FILL_PERCENT / 100;
    let target = if pack_left {
        full
    } else {
        header + total.div_ceil(total.div_ceil(full - header).max(2))
    };
    // An internal node keeps two cells where they fit.
    let least = 1 + skip;
    let mut start = 0;
    while start < n {
        let (mut end, mut size) = (start, header);
        while end < n && size + sizes[end] <= cap && (end < start + least || size < target) {
            size += sizes[end];
            end += 1;
        }
        // A run must be left for after the cell that moves up.
        if skip == 1 && end + 1 == n && end > start + 1 {
            end -= 1;
        }
        // A cell always fits in a node; this keeps the loop going if one did not.
        end = end.max(start + 1);
        runs.push(start..end);
        start = end + skip;
    }
    // The last node shares with the one before it when it would be small.
    if !pack_left
        && let [.., before, last] = runs.as_slice()
        && header + sizes[last.clone()].iter().sum::<usize>() < underflow_threshold(page_size)
    {
        let (from, to) = (before.start, last.end);
        if let Some(at) = pick_split(&sizes[from..to], header, cap, skip, &|_| true) {
            let len = runs.len();
            runs[len - 2] = from..from + at;
            runs[len - 1] = from + at + skip..to;
        }
    }
}

#[cfg(test)]
pub(super) fn cut(sizes: &[usize], header: usize, page_size: u32, skip: usize, pack_left: bool) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    cut_into(sizes, header, page_size, skip, pack_left, &mut runs);
    runs
}

