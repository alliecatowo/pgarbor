//! Applies many sorted operations in one walk of the tree: a page that takes several of them is
//! decoded and written once, not once for each.

use crate::btree::delete::pick_split;
use crate::btree::node::{
    decode_node, max_inline_value, node_capacity, underflow_threshold, write_node, InternalEntry, InternalNode,
    LeafEntry, LeafNode, LeafValue, Node, INTERNAL_CELL_OVERHEAD, INTERNAL_HEADER_LEN, LEAF_HEADER_LEN, SLOT_LEN,
};
use crate::btree::overflow::{release_overflow, write_overflow};
use crate::error;
use crate::pager::PageSink;
use pgarbor_common::{PageId, Result};
use std::ops::Range;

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
    let Some(mut content) = apply_node(sink, root, Vec::new(), None, ops, true, 0)? else { return Ok(root) };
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
        let mut pieces = write(sink, content)?;
        if pieces.len() <= 1 {
            return Ok(pieces.pop().map_or(PageId::NONE, |p| p.1));
        }
        let level = level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
        content = Content { lower: Vec::new(), cells: Cells::Internal(level, pieces), old: Vec::new(), append: true };
    }
    Err(error::corrupt("b-tree too deep, possible cycle"))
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
            child.0 = lower.clone();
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
            apply_node(sink, child.1, child.0.clone(), Some(child_level), mine, last, depth + 1)?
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
        join_small(sink, &mut slots, child_level)?;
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
            Slot::Changed(content) => pieces.append(&mut write(sink, content)?),
        }
    }
    Ok(Some(Content { lower, cells: Cells::Internal(level, pieces), old, append }))
}

/// Joins the last two slots while one of them cannot be a node at `level` by itself.
fn join_small(sink: &mut dyn PageSink, slots: &mut Vec<Slot>, level: u16) -> Result<()> {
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
        slots.push(Slot::Changed(join(sink, a, b)?));
    }
    Ok(())
}

/// The cells of `a` and of `b`, which comes after it, at the higher of their levels.
fn join(sink: &mut dyn PageSink, mut a: Content, mut b: Content) -> Result<Content> {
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
        let joined = join(sink, below, b)?;
        children.append(&mut write(sink, joined)?);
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
        let joined = join(sink, a, below)?;
        b.lower.clone_from(&joined.lower);
        let mut pieces = write(sink, joined)?;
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
fn write(sink: &mut dyn PageSink, content: Content) -> Result<Vec<Piece>> {
    let ps = sink.page_size();
    let Content { mut lower, cells, mut old, append } = content;
    // The first page is taken first.
    old.reverse();
    let mut pieces = Vec::new();
    match cells {
        Cells::Leaf(entries) => {
            let sizes: Vec<usize> = entries.iter().map(LeafEntry::encoded_len).collect();
            let runs = cut(&sizes, LEAF_HEADER_LEN, ps, 0, append);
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
        Cells::Internal(level, children) => {
            let sizes: Vec<usize> = children.iter().skip(1).map(separator_len).collect();
            let runs = cut(&sizes, INTERNAL_HEADER_LEN, ps, 1, append);
            let mut rest = children.into_iter();
            for (i, run) in runs.into_iter().enumerate() {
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

/// The runs of cells that each become one node. `skip` cells between two runs go to the parent.
/// `pack_left` fills each node but the last, for keys that are added at the end of the tree.
fn cut(sizes: &[usize], header: usize, page_size: u32, skip: usize, pack_left: bool) -> Vec<Range<usize>> {
    let cap = node_capacity(page_size);
    let n = sizes.len();
    let total: usize = sizes.iter().sum();
    if header + total <= cap {
        if n == 0 && skip == 0 {
            return Vec::new();
        }
        let all = 0..n;
        return vec![all];
    }
    let full = cap * crate::btree::bulk::BULK_FILL_PERCENT / 100;
    let target = if pack_left {
        full
    } else {
        header + total.div_ceil(total.div_ceil(full - header).max(2))
    };
    // An internal node keeps two cells where they fit.
    let least = 1 + skip;
    let mut runs: Vec<Range<usize>> = Vec::new();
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
}
