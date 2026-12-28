//! Applies many sorted operations in one walk of the tree: a page that takes several of them is
//! decoded and written once, not once for each.

use crate::btree::delete::pick_split;
use crate::btree::node::{
    decode_node, internal_cell_at, internal_child_for_header, internal_child_from, internal_header,
    leaf_apply_ops_raw, leaf_replace_same_size_inline, leaf_spans_into, max_inline_value,
    node_capacity, patch_internal_child_at, span_key, underflow_threshold, write_node,
    InternalEntry, InternalNode, LeafEntry, LeafInPlaceOutcome, LeafNode, LeafSpan, LeafValue,
    Node, INTERNAL_CELL_OVERHEAD, INTERNAL_HEADER_LEN, LEAF_HEADER_LEN, SLOT_LEN,
};
use crate::btree::overflow::{release_overflow, write_overflow};
use crate::error;
use crate::format::consts::PageKind;
use crate::pager::PageSink;
use pgarbor_common::{PageId, Result};
use std::ops::Range;

/// Reusable scratch buffers for `apply_sorted` to avoid per-node heap allocations.
#[derive(Default)]
struct ApplyScratch {
    leaf: Vec<LeafSpan>,
    sizes: Vec<usize>,
    runs: Vec<Range<usize>>,
}

enum FastOutcome {
    Unchanged,
    Replaced(PageId),
    Fallback,
}

/// A key and its new value, or `None` to delete it.
pub(crate) type Op<'a> = (&'a [u8], Option<&'a [u8]>);

/// A node and the smallest key that routes to it.
type Piece = (Vec<u8>, PageId);

const MAX_DEPTH: usize = 64;

/// The cells of one changed node, or of several neighbors, before they are written as nodes.
struct Content {
    /// The smallest key that routes here.
    lower: Vec<u8>,
    cells: Cells,
    /// The pages the cells came from: the new nodes take their places.
    old: Vec<PageId>,
    /// Keys were only added at the end of the tree: the nodes are filled from the left, and a small
    /// last one stays small.
    append: bool,
}

enum Cells {
    Leaf(Vec<LeafEntry>),
    /// The level of the node and its children. The key of the first child is not used.
    Internal(u16, Vec<Piece>),
}

impl Content {
    fn level(&self) -> u16 {
        match &self.cells {
            Cells::Leaf(_) => 0,
            Cells::Internal(level, _) => *level,
        }
    }

    fn is_empty(&self) -> bool {
        match &self.cells {
            Cells::Leaf(entries) => entries.is_empty(),
            Cells::Internal(_, children) => children.is_empty(),
        }
    }

    /// Too small to be a node of its own.
    fn is_small(&self, page_size: u32) -> bool {
        let len = match &self.cells {
            Cells::Leaf(entries) => LEAF_HEADER_LEN + entries.iter().map(LeafEntry::encoded_len).sum::<usize>(),
            Cells::Internal(_, children) if children.len() < 2 => return true,
            Cells::Internal(_, children) => INTERNAL_HEADER_LEN + children.iter().skip(1).map(separator_len).sum::<usize>(),
        };
        !self.append && len < underflow_threshold(page_size)
    }
}

fn separator_len(piece: &Piece) -> usize {
    SLOT_LEN + INTERNAL_CELL_OVERHEAD + piece.0.len()
}

/// A child of a node that is being changed.
enum Slot {
    Kept(Piece),
    Changed(Content),
}

/// Applies `ops`, which have strictly ascending keys of a length the tree takes, and returns the
/// new root.
pub(crate) fn apply_sorted(sink: &mut dyn PageSink, root: PageId, ops: &[Op]) -> Result<PageId> {
    if ops.is_empty() {
        return Ok(root);
    }
    let mut scratch = ApplyScratch::default();
    match try_apply_fast(sink, root, None, ops, true, 0, &mut scratch)? {
        FastOutcome::Unchanged => return Ok(root),
        FastOutcome::Replaced(new_root) => return Ok(new_root),
        FastOutcome::Fallback => {}
    }
    let Some(mut content) = apply_node(sink, root, Vec::new(), None, ops, true, 0, &mut scratch)? else {
        return Ok(root);
    };
    for _ in 0..MAX_DEPTH {
        // An internal root with one child gives its place to the child.
        if let Cells::Internal(_, children) = &content.cells
            && let [(_, child)] = children.as_slice()
        {
            let child = *child;
            for page in content.old {
                sink.release_page(page)?;
            }
            content = open(sink, (Vec::new(), child))?;
            if let Cells::Internal(_, children) = &content.cells
                && children.len() < 2
            {
                continue;
            }
            return Ok(child);
        }
        let level = content.level();
        let mut pieces = write(sink, content, &mut scratch)?;
        if pieces.len() <= 1 {
            return Ok(pieces.pop().map_or(PageId::NONE, |p| p.1));
        }
        let level = level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
        content = Content { lower: Vec::new(), cells: Cells::Internal(level, pieces), old: Vec::new(), append: true };
    }
    Err(error::corrupt("b-tree too deep, possible cycle"))
}

enum StagedNode {
    Leaf {
        old: PageId,
        payload: Vec<u8>,
    },
    Internal {
        old: PageId,
        payload: Vec<u8>,
        patches: Vec<(usize, PageId, StagedNode)>,
    },
}

enum StagedOutcome {
    Unchanged,
    Replaced(StagedNode),
    Fallback,
}

/// Fast zero-node-decode path when all `ops` land in inline leaves (single-leaf OR multi-leaf)
/// that neither split, empty, nor underflow.
/// Reads purely through `sink` and only writes pages once every touched leaf succeeds, so a
/// `FastOutcome::Fallback` leaves zero unreachable private pages behind.
fn try_apply_fast(
    sink: &mut dyn PageSink,
    page: PageId,
    expect_level: Option<u16>,
    ops: &[Op],
    rightmost: bool,
    depth: usize,
    scratch: &mut ApplyScratch,
) -> Result<FastOutcome> {
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    let page_ref = sink.read_page(page)?;
    match page_ref.kind {
        PageKind::Leaf => {
            if expect_level.is_some_and(|expected| expected != 0) {
                return Ok(FastOutcome::Fallback);
            }
            let ps = sink.page_size();
            let cap = node_capacity(ps);
            let max_inline = max_inline_value(ps);
            let min_inplace_len = if depth == 0 { 0 } else { underflow_threshold(ps) };
            match leaf_replace_same_size_inline(page_ref.id, &page_ref.payload, ops, max_inline, min_inplace_len, cap)? {
                LeafInPlaceOutcome::Unchanged => return Ok(FastOutcome::Unchanged),
                LeafInPlaceOutcome::Replaced(payload) => {
                    drop(page_ref);
                    return Ok(FastOutcome::Replaced(sink.cow_write(page, PageKind::Leaf, payload)?));
                }
                LeafInPlaceOutcome::Fallback => {}
            }
            let spans = &mut scratch.leaf;
            leaf_spans_into(page_ref.id, &page_ref.payload, spans)?;
            let append = rightmost
                && spans
                    .last()
                    .is_none_or(|last| ops.first().is_some_and(|op| op.0 > span_key(&page_ref.payload, last)));
            let min_len = if depth == 0 || append { 0 } else { underflow_threshold(ps) };
            match leaf_apply_ops_raw(&page_ref.payload, spans, ops, max_inline, min_len, cap) {
                Some(None) => Ok(FastOutcome::Unchanged),
                Some(Some(payload)) => {
                    drop(page_ref);
                    Ok(FastOutcome::Replaced(sink.cow_write(page, PageKind::Leaf, payload)?))
                }
                None => Ok(FastOutcome::Fallback),
            }
        }
        PageKind::Internal => {
            let (level, first_child, nkeys, slots_end) = internal_header(page_ref.id, &page_ref.payload)?;
            if expect_level.is_some_and(|expected| expected != level) {
                return Ok(FastOutcome::Fallback);
            }
            let child_level = level
                .checked_sub(1)
                .ok_or_else(|| error::invalid_page(page, "internal node with level 0"))?;
            let route = internal_child_for_header(
                page_ref.id,
                &page_ref.payload,
                first_child,
                nkeys,
                slots_end,
                ops[0].0,
            )?;
            let single_child = if ops.len() <= 1 || route.child_idx >= nkeys {
                true
            } else {
                let (_, _, next_sep) = internal_cell_at(page_ref.id, &page_ref.payload, slots_end, route.child_idx)?;
                ops[ops.len() - 1].0 < next_sep
            };
            if single_child {
                let last = rightmost && route.child_idx == nkeys;
                match try_apply_fast(sink, route.child, Some(child_level), ops, last, depth + 1, scratch)? {
                    FastOutcome::Unchanged => Ok(FastOutcome::Unchanged),
                    FastOutcome::Replaced(new_child) if new_child == route.child => Ok(FastOutcome::Unchanged),
                    FastOutcome::Replaced(new_child) => {
                        let payload = patch_internal_child_at(&page_ref.payload, route.child_off, new_child);
                        drop(page_ref);
                        Ok(FastOutcome::Replaced(sink.cow_write(page, PageKind::Internal, payload)?))
                    }
                    FastOutcome::Fallback => Ok(FastOutcome::Fallback),
                }
            } else {
                // Multi-child path: stage all modified subtrees read-only first so any fallback
                // writes zero pages to `sink`.
                let staged = try_apply_staged_internal(
                    sink,
                    page,
                    &page_ref.payload,
                    level,
                    nkeys,
                    slots_end,
                    route,
                    ops,
                    rightmost,
                    depth,
                    scratch,
                )?;
                drop(page_ref);
                match staged {
                    StagedOutcome::Unchanged => Ok(FastOutcome::Unchanged),
                    StagedOutcome::Fallback => Ok(FastOutcome::Fallback),
                    StagedOutcome::Replaced(node) => Ok(FastOutcome::Replaced(commit_staged(sink, node)?)),
                }
            }
        }
        _ => Ok(FastOutcome::Fallback),
    }
}

fn try_apply_staged(
    src: &dyn crate::pager::PageSource,
    page: PageId,
    expect_level: Option<u16>,
    ops: &[Op],
    rightmost: bool,
    depth: usize,
    scratch: &mut ApplyScratch,
) -> Result<StagedOutcome> {
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    let page_ref = src.read_page(page)?;
    match page_ref.kind {
        PageKind::Leaf => {
            if expect_level.is_some_and(|expected| expected != 0) {
                return Ok(StagedOutcome::Fallback);
            }
            let ps = src.page_size();
            let cap = node_capacity(ps);
            let max_inline = max_inline_value(ps);
            let min_inplace_len = if depth == 0 { 0 } else { underflow_threshold(ps) };
            match leaf_replace_same_size_inline(page_ref.id, &page_ref.payload, ops, max_inline, min_inplace_len, cap)? {
                LeafInPlaceOutcome::Unchanged => return Ok(StagedOutcome::Unchanged),
                LeafInPlaceOutcome::Replaced(payload) => {
                    return Ok(StagedOutcome::Replaced(StagedNode::Leaf { old: page, payload }));
                }
                LeafInPlaceOutcome::Fallback => {}
            }
            let spans = &mut scratch.leaf;
            leaf_spans_into(page_ref.id, &page_ref.payload, spans)?;
            let append = rightmost
                && spans
                    .last()
                    .is_none_or(|last| ops.first().is_some_and(|op| op.0 > span_key(&page_ref.payload, last)));
            let min_len = if depth == 0 || append { 0 } else { underflow_threshold(ps) };
            match leaf_apply_ops_raw(&page_ref.payload, spans, ops, max_inline, min_len, cap) {
                Some(None) => Ok(StagedOutcome::Unchanged),
                Some(Some(payload)) => Ok(StagedOutcome::Replaced(StagedNode::Leaf { old: page, payload })),
                None => Ok(StagedOutcome::Fallback),
            }
        }
        PageKind::Internal => {
            let (level, first_child, nkeys, slots_end) = internal_header(page_ref.id, &page_ref.payload)?;
            if expect_level.is_some_and(|expected| expected != level) {
                return Ok(StagedOutcome::Fallback);
            }
            let route = internal_child_for_header(
                page_ref.id,
                &page_ref.payload,
                first_child,
                nkeys,
                slots_end,
                ops[0].0,
            )?;
            try_apply_staged_internal(
                src,
                page,
                &page_ref.payload,
                level,
                nkeys,
                slots_end,
                route,
                ops,
                rightmost,
                depth,
                scratch,
            )
        }
        _ => Ok(StagedOutcome::Fallback),
    }
}

#[allow(clippy::too_many_arguments)]
fn try_apply_staged_internal(
    src: &dyn crate::pager::PageSource,
    page: PageId,
    payload: &[u8],
    level: u16,
    nkeys: usize,
    slots_end: usize,
    mut route: crate::btree::node::InternalRoute,
    mut rest: &[Op],
    rightmost: bool,
    depth: usize,
    scratch: &mut ApplyScratch,
) -> Result<StagedOutcome> {
    let child_level = level
        .checked_sub(1)
        .ok_or_else(|| error::invalid_page(page, "internal node with level 0"))?;
    let mut patches: Vec<(usize, PageId, StagedNode)> = Vec::new();
    let mut prev_sep: Option<&[u8]> = None;

    while !rest.is_empty() {
        let (mine, next_rest, next_state) = if route.child_idx < nkeys {
            let (next_child, next_child_off, next_sep) = internal_cell_at(page, payload, slots_end, route.child_idx)?;
            if let Some(prev) = prev_sep
                && next_sep <= prev
            {
                return Err(error::invalid_page(page, format!("keys out of order at cell {}", route.child_idx)));
            }
            let end = if rest.len() <= 8 {
                let mut i = 0;
                while i < rest.len() && rest[i].0 < next_sep {
                    i += 1;
                }
                i
            } else {
                rest.partition_point(|op| op.0 < next_sep)
            };
            if end == 0 {
                return Ok(StagedOutcome::Fallback);
            }
            let (mine, next_rest) = rest.split_at(end);
            (mine, next_rest, Some((route.child_idx + 1, next_child, next_child_off, next_sep)))
        } else {
            (rest, &[][..], None)
        };
        let last = rightmost && route.child_idx == nkeys;
        match try_apply_staged(src, route.child, Some(child_level), mine, last, depth + 1, scratch)? {
            StagedOutcome::Unchanged => {}
            StagedOutcome::Replaced(child_node) => {
                patches.push((route.child_off, route.child, child_node));
            }
            StagedOutcome::Fallback => return Ok(StagedOutcome::Fallback),
        }
        rest = next_rest;
        if rest.is_empty() {
            break;
        }
        let Some((start_idx, lo_child, lo_off, lo_sep)) = next_state else {
            break;
        };
        prev_sep = Some(lo_sep);
        route = internal_child_from(page, payload, start_idx, nkeys, slots_end, lo_child, lo_off, Some(lo_sep), rest[0].0)?;
    }

    if patches.is_empty() {
        Ok(StagedOutcome::Unchanged)
    } else {
        Ok(StagedOutcome::Replaced(StagedNode::Internal { old: page, payload: payload.to_vec(), patches }))
    }
}

fn commit_staged(sink: &mut dyn PageSink, node: StagedNode) -> Result<PageId> {
    match node {
        StagedNode::Leaf { old, payload } => sink.cow_write(old, PageKind::Leaf, payload),
        StagedNode::Internal { old, mut payload, patches } => {
            let mut any_changed = false;
            for (child_off, old_child, child_node) in patches {
                let new_child = commit_staged(sink, child_node)?;
                if new_child != old_child {
                    payload[child_off..child_off + 8].copy_from_slice(&new_child.0.to_le_bytes());
                    any_changed = true;
                }
            }
            if !any_changed {
                return Ok(old);
            }
            sink.cow_write(old, PageKind::Internal, payload)
        }
    }
}

/// The cells of the node at `page`.
fn open(sink: &mut dyn PageSink, (lower, page): Piece) -> Result<Content> {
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

/// The new cells of the node at `page`, or `None` when it stays as it is. They can be of a lower
/// level than the node was, when only one child is left.
fn apply_node(
    sink: &mut dyn PageSink,
    page: PageId,
    lower: Vec<u8>,
    expect_level: Option<u16>,
    mut ops: &[Op],
    rightmost: bool,
    depth: usize,
    scratch: &mut ApplyScratch,
) -> Result<Option<Content>> {
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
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
            apply_node(sink, child.1, child.0.clone(), Some(child_level), mine, last, depth + 1, scratch)?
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

/// The cells of `a` and of `b`, which comes after it, at the higher of their levels.
fn join(sink: &mut dyn PageSink, mut a: Content, mut b: Content, scratch: &mut ApplyScratch) -> Result<Content> {
    let missing = || error::corrupt("b-tree internal node without children");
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
fn write(sink: &mut dyn PageSink, content: Content, scratch: &mut ApplyScratch) -> Result<Vec<Piece>> {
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
fn cut(sizes: &[usize], header: usize, page_size: u32, skip: usize, pack_left: bool) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    cut_into(sizes, header, page_size, skip, pack_left, &mut runs);
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_keeps_every_run_within_a_page() {
        let sizes = vec![500; 100];
        for (skip, pack_left) in [(0, false), (0, true), (1, false), (1, true)] {
            let runs = cut(&sizes, 16, 4096, skip, pack_left);
            let mut next = 0;
            for run in &runs {
                assert_eq!(run.start, next);
                assert!(16 + sizes[run.clone()].iter().sum::<usize>() <= node_capacity(4096));
                next = run.end + skip;
            }
            assert_eq!(runs.last().map(|r| r.end), Some(100));
        }
    }

    #[test]
    fn apply_sorted_fast_path_matches_model_on_multilevel_tree() {
        use crate::btree::read::get;
        use crate::container::Container;
        use crate::container::options::{CreateOptions, SyncMode};
        use crate::io::MemVfs;
        use std::collections::BTreeMap;
        use std::path::Path;
        use std::sync::Arc;

        let vfs = Arc::new(MemVfs::new());
        let opts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        let c = Container::create_with(vfs, Path::new("/apply_fast.pga"), &opts).unwrap();
        let mut w = c.begin_write().unwrap();
        let mut model = BTreeMap::new();
        let mut root = PageId::NONE;
        for i in 0..800u32 {
            let k = format!("key-{i:05}").into_bytes();
            let v = format!("val-{i:05}-padding-bytes").into_bytes();
            root = w.put(root, &k, &v).unwrap().root;
            model.insert(k, v);
        }

        // Single-op no-op must return the exact same root PageId.
        let same_k = b"key-00400";
        let same_v = b"val-00400-padding-bytes";
        let noop_root = apply_sorted(&mut w, root, &[(same_k.as_slice(), Some(same_v.as_slice()))]).unwrap();
        assert_eq!(noop_root, root);

        // Single-op inline update (fast path) and small same-leaf batch.
        let upd_k = b"key-00400".to_vec();
        let upd_v = b"val-00400-UPDATED".to_vec();
        root = apply_sorted(&mut w, root, &[(upd_k.as_slice(), Some(upd_v.as_slice()))]).unwrap();
        model.insert(upd_k, upd_v);

        let batch: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
            (b"key-00401".to_vec(), Some(b"new-401".to_vec())),
            (b"key-00402".to_vec(), None),
            (b"key-00402a".to_vec(), Some(b"inserted-402a".to_vec())),
            (b"key-00403".to_vec(), Some(b"new-403".to_vec())),
        ];
        let ops: Vec<Op<'_>> = batch.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
        root = apply_sorted(&mut w, root, &ops).unwrap();
        for (k, v) in batch {
            match v {
                Some(val) => {
                    model.insert(k, val);
                }
                None => {
                    model.remove(&k);
                }
            }
        }

        // Cross-leaf batch including a large overflow value (exercises fallback cleanly).
        let big = vec![b'Z'; 2500];
        let cross: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
            (b"key-00001".to_vec(), Some(big)),
            (b"key-00200".to_vec(), None),
            (b"key-00799".to_vec(), Some(b"tail-799".to_vec())),
        ];
        let cross_ops: Vec<Op<'_>> = cross.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
        root = apply_sorted(&mut w, root, &cross_ops).unwrap();
        for (k, v) in cross {
            match v {
                Some(val) => {
                    model.insert(k, val);
                }
                None => {
                    model.remove(&k);
                }
            }
        }

        for (k, v) in &model {
            assert_eq!(get(&w, root, k).unwrap().as_deref(), Some(v.as_slice()));
        }
        assert_eq!(get(&w, root, b"key-00402").unwrap(), None);
        assert_eq!(get(&w, root, b"key-00200").unwrap(), None);
        w.set_directory_root(root);
        w.commit().unwrap();
    }

    #[test]
    fn apply_sorted_same_size_inplace_and_single_child_ptr_replace() {
        use crate::btree::read::get;
        use crate::container::options::{CreateOptions, SyncMode};
        use crate::container::Container;
        use crate::io::MemVfs;
        use crate::pager::PageSource;
        use std::collections::BTreeMap;
        use std::path::Path;
        use std::sync::Arc;

        let vfs = Arc::new(MemVfs::new());
        let opts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        let c = Container::create_with(vfs, Path::new("/apply_inplace.pga"), &opts).unwrap();
        let mut w = c.begin_write().unwrap();
        let mut model = BTreeMap::new();
        let mut root = PageId::NONE;
        for i in 0..1200u32 {
            let k = format!("acc-{i:06}").into_bytes();
            let v = format!("bal-{i:06}-0000").into_bytes();
            root = w.put(root, &k, &v).unwrap().root;
            model.insert(k, v);
        }
        w.set_directory_root(root);
        w.commit().unwrap();

        // Update both child0 subtree and later child subtrees with same-size inline values.
        let orig_snap = c.snapshot();
        let before_root_page = orig_snap.read_page(orig_snap.directory_root()).unwrap();
        assert_eq!(before_root_page.kind, PageKind::Internal);
        let before_root_payload = before_root_page.payload.clone();
        drop(before_root_page);

        for target in [0u32, 1, 50, 500, 1199] {
            let mut w = c.begin_write().unwrap();
            let root = w.directory_root();
            let k = format!("acc-{target:06}").into_bytes();
            let v = format!("bal-{target:06}-9999").into_bytes();
            let new_root = apply_sorted(&mut w, root, &[(k.as_slice(), Some(v.as_slice()))]).unwrap();
            assert_ne!(new_root, root);
            // Verify root page length and separator bytes are unchanged except for the 8-byte child pointer.
            let old_p = w.read_page(root).unwrap();
            let new_p = w.read_page(new_root).unwrap();
            assert_eq!(old_p.payload.len(), new_p.payload.len());
            let mut diff_positions = Vec::new();
            for (idx, (a, b)) in old_p.payload.iter().zip(new_p.payload.iter()).enumerate() {
                if a != b {
                    diff_positions.push(idx);
                }
            }
            assert!(!diff_positions.is_empty(), "target {target}");
            let first_diff = diff_positions[0];
            let last_diff = *diff_positions.last().unwrap();
            if target != 1199 {
                assert!(
                    last_diff - first_diff < 8,
                    "target {target}: expected only one 8-byte child ptr diff, got {diff_positions:?}"
                );
            }
            drop(old_p);
            drop(new_p);
            w.set_directory_root(new_root);
            w.commit().unwrap();
            model.insert(k, v);
        }

        let mut w = c.begin_write().unwrap();
        let mut root = w.directory_root();
        // Re-applying identical value is a true no-op returning the same root.
        let noop_k = b"acc-000500";
        let noop_v = b"bal-000500-9999";
        assert_eq!(apply_sorted(&mut w, root, &[(noop_k.as_slice(), Some(noop_v.as_slice()))]).unwrap(), root);

        // Multi-op same-size update within the same leaf (keys 0, 1, 2).
        let multi: Vec<(Vec<u8>, Vec<u8>)> = (0..3u32)
            .map(|i| (format!("acc-{i:06}").into_bytes(), format!("bal-{i:06}-7777").into_bytes()))
            .collect();
        let multi_ops: Vec<Op<'_>> = multi.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
        root = apply_sorted(&mut w, root, &multi_ops).unwrap();
        for (k, v) in multi {
            model.insert(k, v);
        }

        // Ensure original committed root payload bytes remain intact (CoW immutability).
        assert_eq!(orig_snap.read_page(orig_snap.directory_root()).unwrap().payload, before_root_payload);
        assert_eq!(get(&orig_snap, orig_snap.directory_root(), b"acc-000000").unwrap().as_deref(), Some(&b"bal-000000-0000"[..]));

        for (k, v) in &model {
            assert_eq!(get(&w, root, k).unwrap().as_deref(), Some(v.as_slice()));
        }
        w.set_directory_root(root);
        w.commit().unwrap();
    }

    #[test]
    fn apply_sorted_multi_leaf_fast_path_matches_model_and_writes_nothing_on_fallback() {
        use crate::btree::read::get;
        use crate::container::options::{CreateOptions, SyncMode};
        use crate::container::Container;
        use crate::io::MemVfs;
        use crate::pager::PageSource;
        use std::collections::BTreeMap;
        use std::path::Path;
        use std::sync::Arc;

        let vfs = Arc::new(MemVfs::new());
        let opts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        let c = Container::create_with(vfs, Path::new("/apply_multi.pga"), &opts).unwrap();
        let mut w = c.begin_write().unwrap();
        let mut model = BTreeMap::new();
        let mut root = PageId::NONE;
        for i in 0..2_000u32 {
            let k = format!("row-{i:06}").into_bytes();
            let v = format!("payload-{i:06}-init").into_bytes();
            root = w.put(root, &k, &v).unwrap().root;
            model.insert(k, v);
        }
        w.set_directory_root(root);
        w.commit().unwrap();

        let orig_snap = c.snapshot();
        let orig_root = orig_snap.directory_root();
        let orig_root_payload = orig_snap.read_page(orig_root).unwrap().payload.clone();

        // 1. Multi-leaf same-size inline updates across 8 distinct leaves in ONE walk.
        let mut w = c.begin_write().unwrap();
        let batch_same: Vec<(Vec<u8>, Vec<u8>)> = (0..8u32)
            .map(|s| {
                let id = s * 250 + 5;
                (format!("row-{id:06}").into_bytes(), format!("payload-{id:06}-upd1").into_bytes())
            })
            .collect();
        let ops_same: Vec<Op<'_>> = batch_same.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
        let before_dirty = w.dirty_pages();
        let mut scratch = ApplyScratch::default();
        let FastOutcome::Replaced(new_root) = try_apply_fast(&mut w, orig_root, None, &ops_same, true, 0, &mut scratch).unwrap() else {
            panic!("expected multi-leaf fast path to handle 8 same-size updates");
        };
        assert_ne!(new_root, orig_root);
        // Should write at most 1 root + 8 leaves (or slightly more if 3-level tree, far below full decode).
        let wrote = w.dirty_pages() - before_dirty;
        assert!(wrote <= 12, "unexpected dirty page count: {wrote}");
        for (k, v) in batch_same {
            model.insert(k, v);
        }

        // 2. Multi-leaf mixed variable-length updates, inserts, and deletes in ONE walk.
        let batch_var: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
            (b"row-000010".to_vec(), Some(b"short".to_vec())),
            (b"row-000010a".to_vec(), Some(b"brand-new-inline-row".to_vec())),
            (b"row-000400".to_vec(), None),
            (b"row-000900".to_vec(), Some(b"much-longer-inline-value-than-before-123456".to_vec())),
            (b"row-001500".to_vec(), None),
            (b"row-001999".to_vec(), Some(b"end-updated".to_vec())),
        ];
        let ops_var: Vec<Op<'_>> = batch_var.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
        let FastOutcome::Replaced(new_root2) = try_apply_fast(&mut w, new_root, None, &ops_var, true, 0, &mut scratch).unwrap() else {
            panic!("expected multi-leaf fast path to handle mixed inline ops");
        };
        for (k, v) in batch_var {
            match v {
                Some(val) => {
                    model.insert(k, val);
                }
                None => {
                    model.remove(&k);
                }
            }
        }

        // 3. Re-applying unchanged multi-leaf ops returns FastOutcome::Unchanged with 0 dirty pages.
        let dirty_before_noop = w.dirty_pages();
        let noop_pairs: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (b"row-000010".to_vec(), b"short".to_vec()),
            (b"row-001999".to_vec(), b"end-updated".to_vec()),
        ];
        let noop_ops: Vec<Op<'_>> = noop_pairs.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
        assert!(matches!(
            try_apply_fast(&mut w, new_root2, None, &noop_ops, true, 0, &mut scratch).unwrap(),
            FastOutcome::Unchanged
        ));
        assert_eq!(w.dirty_pages(), dirty_before_noop);

        // 4. Fallback on overflow value in a later leaf writes ZERO dirty pages.
        let big = vec![b'X'; 3000];
        let dirty_before_fb = w.dirty_pages();
        let fb_ops: Vec<Op<'_>> = vec![
            (b"row-000011".as_slice(), Some(b"payload-000011-chg1".as_slice())),
            (b"row-001800".as_slice(), Some(big.as_slice())),
        ];
        assert!(matches!(
            try_apply_fast(&mut w, new_root2, None, &fb_ops, true, 0, &mut scratch).unwrap(),
            FastOutcome::Fallback
        ));
        assert_eq!(w.dirty_pages(), dirty_before_fb, "fallback must write zero pages");

        // Full apply_sorted handles the fallback cleanly.
        let final_root = apply_sorted(&mut w, new_root2, &fb_ops).unwrap();
        model.insert(b"row-000011".to_vec(), b"payload-000011-chg1".to_vec());
        model.insert(b"row-001800".to_vec(), big);

        // Original committed snapshot remains 100% untouched (CoW safety).
        assert_eq!(orig_snap.read_page(orig_root).unwrap().payload, orig_root_payload);
        assert_eq!(get(&orig_snap, orig_root, b"row-000005").unwrap().as_deref(), Some(&b"payload-000005-init"[..]));
        assert_eq!(get(&orig_snap, orig_root, b"row-000400").unwrap().as_deref(), Some(&b"payload-000400-init"[..]));

        for (k, v) in &model {
            assert_eq!(get(&w, final_root, k).unwrap().as_deref(), Some(v.as_slice()));
        }
        assert_eq!(get(&w, final_root, b"row-000400").unwrap(), None);
        assert_eq!(get(&w, final_root, b"row-001500").unwrap(), None);
        w.set_directory_root(final_root);
        w.commit().unwrap();
    }
}
