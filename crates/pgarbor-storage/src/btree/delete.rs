//! Copy-on-write delete with rebalancing (STORE-08). Lease STO-09 (sonnet).
use crate::btree::node::{
    decode_node, leaf_spans, leaf_splice, node_capacity, span_key, span_value, underflow_threshold,
    write_node, InternalEntry, InternalNode, InternalView, LeafEntry, LeafNode, LeafSpan,
    LeafValue, LeafValueRef, LeafView, Node, INTERNAL_CELL_OVERHEAD, INTERNAL_HEADER_LEN,
    LEAF_CELL_OVERHEAD, LEAF_HEADER_LEN, OVERFLOW_REF_LEN, SLOT_LEN, VTAG_OVERFLOW,
};
use crate::btree::overflow::release_overflow;
use crate::error;
use crate::format::consts::PageKind;
use crate::pager::PageSink;
use pgarbor_common::{PageId, PgError, Result};
use std::ops::{Bound, Range};

// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeleteResult {
    /// New root; `PageId::NONE` when the tree became empty; unchanged when the key was absent.
    pub root: PageId,
    pub existed: bool,
}

// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeDeleteResult {
    pub root: PageId,
    pub deleted: u64,
}

// CONTRACT
/// Delete `key`. Absent key → `{root, existed: false}` with NO page writes.
///
/// Algorithm (recursive, returns the rewritten child + whether it underflows):
/// - Leaf: remove the entry; if its value was Overflow, `release_overflow`. Write via
///   `write_node(sink, page, ..)` unless the leaf became empty and is not the root (then the
///   parent removes it and calls `sink.release_page(page)`).
/// - Internal at child index `i`: after the child returns, if the child is empty or its
///   `encoded_len() < underflow_threshold(ps)`, rebalance with a sibling: the left sibling `i-1`
///   when `i > 0`, else the right sibling `i+1`. Let L, R be (left, right) of the pair and
///   `sep` the parent separator between them.
///   * Merge if the combined node fits `node_capacity(ps)`: leaves concatenate; internal nodes
///     concatenate as `L.entries + [(sep, R.first_child)] + R.entries`. Write the merged node
///     cow over L's page id, `release_page` R's page id (if R had been rewritten privately in this
///     same operation, releasing makes it reusable), remove the separator entry and R's child
///     pointer from the parent.
///   * Otherwise redistribute so both halves are as byte-balanced as possible (both
///     <= capacity): leaves move boundary entries and the new separator is the first key of the
///     new right leaf; internal nodes rotate through the parent (the old `sep` moves down, a
///     boundary key moves up). Write both cow, update the separator.
///   * A sibling is only read, never modified unless merged/redistributed (then cow).
/// - Root fix-up: internal root with zero separators → new root = its only child
///   (`release_page(old root)`); empty leaf root → `PageId::NONE` (`release_page`).
///
/// Errors: structural corruption → XX001 (checks as in `read::get`).
/// Example: tree {a,b,c}; delete(b"b") → existed; get(b"b") == None; delete(b"zz") → !existed.
pub fn delete(sink: &mut dyn PageSink, root: PageId, key: &[u8]) -> Result<DeleteResult> {
    if root.is_none() {
        return Ok(DeleteResult { root, existed: false });
    }
    let mut removed = 0u64;
    let out = del_single_rec(sink, root, key, None, 0, &mut removed)?;
    let root = match out {
        None => root,
        Some(Deleted::Written(id)) => id,
        Some(Deleted::Rewrite(Node::Leaf(l))) if l.entries.is_empty() => {
            sink.release_page(root)?;
            PageId::NONE
        }
        Some(Deleted::Rewrite(Node::Internal(n))) if n.entries.is_empty() => {
            sink.release_page(root)?;
            n.first_child
        }
        Some(Deleted::Rewrite(node)) => write_node(sink, root, &node)?,
    };
    Ok(DeleteResult { root, existed: removed > 0 })
}

/// Sort `keys` in place (duplicates are skipped during matching), then delete them in a single
/// batched pass over the tree so each affected leaf and subtree is rewritten and rebalanced once.
pub fn delete_batch(sink: &mut dyn PageSink, root: PageId, keys: &mut [&[u8]]) -> Result<(PageId, u64)> {
    if root.is_none() || keys.is_empty() {
        return Ok((root, 0));
    }
    keys.sort_unstable();
    delete_sorted(sink, root, keys)
}

/// Delete strictly ascending `keys` in a single recursive walk over the tree, rewriting and
/// rebalancing each affected leaf and subtree once. Returns the new root and how many keys existed.
pub(crate) fn delete_sorted(sink: &mut dyn PageSink, root: PageId, keys: &[&[u8]]) -> Result<(PageId, u64)> {
    if root.is_none() || keys.is_empty() {
        return Ok((root, 0));
    }
    if keys.len() == 1 {
        let r = delete(sink, root, keys[0])?;
        return Ok((r.root, u64::from(r.existed)));
    }
    let mut removed = 0u64;
    let Some(out) = del_batch_rec(sink, root, Vec::new(), None, keys, 0, &mut removed)? else {
        return Ok((root, 0));
    };
    let root = finalize_root(sink, out)?;
    Ok((root, removed))
}

fn empty_range(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> bool {
    match (lower, upper) {
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b)) => a >= b,
        _ => false,
    }
}

// CONTRACT
/// Delete every key within the bounds (DROP TABLE / TRUNCATE of a relation prefix).
/// Uses a single-pass subtree-dropping walk: any subtree whose routing bounds fall strictly
/// inside `(lower, upper)` is counted, its overflow chains released, and its pages released
/// without decoding or rewriting intermediate nodes; partially overlapping leaves and internal
/// nodes are rewritten and rebalanced once per affected subtree. Returns new root and count.
pub fn delete_range(
    sink: &mut dyn PageSink,
    root: PageId,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> Result<RangeDeleteResult> {
    if root.is_none() || empty_range(lower, upper) {
        return Ok(RangeDeleteResult { root, deleted: 0 });
    }
    let mut removed = 0u64;
    let Some(out) = del_range_rec(
        sink,
        DelNodeCtx { page: root, lower_key: Vec::new(), node_lo: None, node_hi: None, depth: 0 },
        KeyRange { lower, upper },
        &mut removed,
    )? else {
        return Ok(RangeDeleteResult { root, deleted: 0 });
    };
    let root = finalize_root(sink, out)?;
    Ok(RangeDeleteResult { root, deleted: removed })
}

/// What deleting from one subtree left to do in its parent (single-key path).
enum Deleted {
    Written(PageId),
    Rewrite(Node),
}

/// A node and the smallest key that routes to it.
type Piece = (Vec<u8>, PageId);

/// Batched/range delete result for one node.
enum DelOutcome {
    /// Subtree is completely empty; pages in `Vec<PageId>` still need `release_page`.
    Empty(Vec<PageId>),
    /// Subtree was rewritten in place (or via CoW) and is already >= underflow threshold.
    Written(PageId),
    /// Subtree is small (below underflow threshold) or collapsed in level and awaits rebalancing.
    Small(DelContent),
}

struct DelContent {
    lower: Vec<u8>,
    cells: DelCells,
    old: Vec<PageId>,
}

enum DelCells {
    /// Compacted raw leaf payload (avoids decoding surviving entries unless rebalancing).
    RawLeaf(PageId, Vec<u8>),
    Leaf(Vec<LeafEntry>),
    Internal(u16, Vec<Piece>),
}

impl DelContent {
    fn level(&self) -> u16 {
        match &self.cells {
            DelCells::RawLeaf(_, _) | DelCells::Leaf(_) => 0,
            DelCells::Internal(level, _) => *level,
        }
    }

    fn is_small(&self, page_size: u32) -> bool {
        let len = match &self.cells {
            DelCells::RawLeaf(_, payload) => payload.len(),
            DelCells::Leaf(entries) => {
                LEAF_HEADER_LEN + entries.iter().map(LeafEntry::encoded_len).sum::<usize>()
            }
            DelCells::Internal(_, children) if children.len() < 2 => return true,
            DelCells::Internal(_, children) => {
                INTERNAL_HEADER_LEN + children.iter().skip(1).map(separator_len).sum::<usize>()
            }
        };
        len < underflow_threshold(page_size)
    }
}

enum DelSlot {
    Kept(Piece),
    Changed(DelContent),
}

fn separator_len(piece: &Piece) -> usize {
    SLOT_LEN + INTERNAL_CELL_OVERHEAD + piece.0.len()
}

/// Maximum descent depth before declaring a cycle (same bound as `read::get`).
const MAX_DEPTH: usize = 64;

fn node_level(n: &Node) -> u16 {
    match n {
        Node::Leaf(_) => 0,
        Node::Internal(i) => i.level,
    }
}

fn is_underflow(n: &Node, ps: u32) -> bool {
    let thr = underflow_threshold(ps);
    match n {
        Node::Leaf(l) => l.entries.is_empty() || l.encoded_len() < thr,
        Node::Internal(i) => i.entries.is_empty() || i.encoded_len() < thr,
    }
}

/// Fast single-key recursive delete preserving zero-copy `leaf_splice` rewriting.
fn del_single_rec(
    sink: &mut dyn PageSink,
    page: PageId,
    key: &[u8],
    expect_level: Option<u16>,
    depth: usize,
    removed: &mut u64,
) -> Result<Option<Deleted>> {
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    let check_level = |got: u16| match expect_level {
        Some(e) if got != e => {
            Err(error::invalid_page(page, format!("b-tree node has level {got}, expected {e}")))
        }
        _ => Ok(()),
    };
    let pg = sink.read_page(page)?;
    let thr = underflow_threshold(sink.page_size());
    if pg.kind != PageKind::Internal {
        if pg.kind == PageKind::Leaf && expect_level.is_none_or(|e| e == 0) {
            let view = LeafView::parse(pg.id, &pg.payload)?;
            let Ok(i) = view.search(key) else { return Ok(None) };
            let cap = node_capacity(sink.page_size());
            if let Some(payload) = leaf_splice(&pg.payload, view.spans(), i, true, None, cap)
                && view.len() > 1
                && payload.len() >= thr
            {
                if let LeafValueRef::Overflow { first, len } = view.value(i) {
                    release_overflow(sink, first, len)?;
                }
                drop(pg);
                *removed = 1;
                return Ok(Some(Deleted::Written(sink.cow_write(page, PageKind::Leaf, payload)?)));
            }
        }
        let mut node = decode_node(&pg)?;
        check_level(node_level(&node))?;
        let Node::Leaf(l) = &mut node else {
            return Err(error::invalid_page(page, "expected a b-tree leaf"));
        };
        let Ok(idx) = l.search(key) else { return Ok(None) };
        let gone = l.entries.remove(idx);
        *removed = 1;
        if let LeafValue::Overflow { first, len } = gone.value {
            release_overflow(sink, first, len)?;
        }
        return Ok(Some(Deleted::Rewrite(node)));
    }
    let view = InternalView::parse(pg.id, &pg.payload)?;
    check_level(view.level())?;
    let i = view.child_index(key);
    let cp = view.child(i);
    let child_level = view
        .level()
        .checked_sub(1)
        .ok_or_else(|| error::invalid_page(page, "internal node with level 0"))?;
    let Some(out) = del_single_rec(sink, cp, key, Some(child_level), depth + 1, removed)? else {
        return Ok(None);
    };
    let (written, child) = match out {
        Deleted::Written(id) => (Some(id), None),
        Deleted::Rewrite(child) if is_underflow(&child, sink.page_size()) => (None, Some(child)),
        Deleted::Rewrite(child) => (Some(write_node(sink, cp, &child)?), None),
    };
    if written == Some(cp) {
        return Ok(Some(Deleted::Written(page)));
    }
    if let Some(nid) = written
        && pg.payload.len() >= thr
    {
        let payload = view.with_child(i, nid);
        return Ok(Some(Deleted::Written(sink.cow_write(page, PageKind::Internal, payload)?)));
    }
    let mut n = view.to_owned_node();
    match (written, child) {
        (Some(nid), _) => n.set_child(i, nid),
        (None, Some(child)) => rebalance(sink, &mut n, i, cp, child)?,
        (None, None) => {
            return Err(PgError::internal("b-tree delete: child neither written nor returned"));
        }
    }
    Ok(Some(Deleted::Rewrite(Node::Internal(n))))
}

#[path = "delete_batch.rs"]
mod delete_batch;
use delete_batch::*;

#[path = "delete_range.rs"]
mod delete_range;
use delete_range::{del_range_rec, rebalance, write_del_content, DelNodeCtx, KeyRange};
pub(crate) use delete_range::pick_split;

#[cfg(test)]
#[path = "delete_tests.rs"]
mod delete_tests;
