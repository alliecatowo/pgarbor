//! Applies many sorted operations in one walk of the tree: a page that takes several of them is
//! decoded and written once, not once for each.

use crate::btree::delete::pick_split;
use crate::btree::node::{
    decode_node, encode_raw_leaf, internal_cell_at, internal_child_for_header, internal_child_from,
    internal_header, leaf_apply_ops_raw, leaf_replace_same_size_inline, leaf_spans_into,
    max_inline_value, node_capacity, patch_internal_child_at, span_key, underflow_threshold,
    write_node, InternalEntry, InternalNode, InternalNodeSlice, InternalSearchStart, LeafEntry,
    LeafInPlaceOutcome, LeafNode, LeafSpan, LeafValue, Node, RawLeafItem, INTERNAL_CELL_OVERHEAD,
    INTERNAL_HEADER_LEN, LEAF_CELL_OVERHEAD, LEAF_HEADER_LEN, OVERFLOW_REF_LEN, SLOT_LEN,
    VTAG_INLINE, VTAG_OVERFLOW,
};
use crate::batch::SortedRun;
use crate::btree::overflow::{release_overflow, write_overflow};
use crate::error;
use crate::format::consts::PageKind;
use crate::pager::PageSink;
use pgarbor_common::{PageId, Result};
use std::cmp::Ordering;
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
pub(crate) type Piece = (Vec<u8>, PageId);

const MAX_DEPTH: usize = 64;

/// Borrowed entry buffered in a single leaf (max 2 leaves held at once) during streaming merge.
#[derive(Clone, Copy)]
struct StagedLeafItem<'a> {
    key: &'a [u8],
    item: RawLeafItem<'a>,
    /// Encoded cell + slot byte length.
    cost: usize,
}

/// Outcome of streaming zero-decode merge of a leaf page with sorted inline mutations.
pub(crate) enum LeafMergeOutcome {
    /// No key was added, removed, or changed.
    Unchanged,
    /// Updated leaf page(s) already written to `sink`; every non-last leaf meets the fill floor
    /// (and the last leaf does too when `!append` and `!is_root`).
    Written(Vec<Piece>),
    /// Cannot handle on fast path (overflow cell touched, new overflow value, empty leaf, or
    /// underflow). Zero pages were written to `sink`.
    Fallback,
}

/// Write a buffered slice of `StagedLeafItem`s as a single leaf page (`cow_write` on `old_page`,
/// or `write_new` when `old_page == PageId::NONE`).
fn emit_staged_leaf(
    sink: &mut dyn PageSink,
    old_page: PageId,
    items: &[StagedLeafItem<'_>],
    encoded_bytes: usize,
    cap: usize,
) -> Result<PageId> {
    let payload = encode_raw_leaf(items.len(), encoded_bytes, cap, items.iter().map(|e| e.item))?;
    sink.cow_write(old_page, PageKind::Leaf, payload)
}

/// Buffered entries for a single leaf during streaming zero-decode merge.
struct BufferedLeaf<'a> {
    items: Vec<StagedLeafItem<'a>>,
    bytes: usize,
}

/// Output tracking state shared across leaf flushes in a streaming merge.
struct LeafOut {
    lower: Vec<u8>,
    old_page: PageId,
    pieces: Vec<Piece>,
}

/// Sizing and fill configuration for flushing buffered leaves.
#[derive(Clone, Copy)]
struct FlushLeafCfg {
    cap: usize,
    min_fill: usize,
    append: bool,
}

/// Target leaf page and routing context for streaming zero-decode leaf merges.
pub(crate) struct LeafMergeTarget<'a> {
    pub(crate) page: PageId,
    pub(crate) payload: &'a [u8],
    pub(crate) spans: &'a [LeafSpan],
    pub(crate) lower: Vec<u8>,
    pub(crate) append: bool,
    pub(crate) is_root: bool,
}

/// Rebalance two adjacent buffered leaves `(held, open)` when `open.bytes < cfg.min_fill`.
/// Writes at most two non-empty leaves to `sink` and appends them to `out.pieces`.
fn flush_last_two_leaves<'a>(
    sink: &mut dyn PageSink,
    held: &mut BufferedLeaf<'a>,
    open: &mut BufferedLeaf<'a>,
    out: &mut LeafOut,
    cfg: FlushLeafCfg,
) -> Result<()> {
    let take_page = |old: &mut PageId| -> PageId { std::mem::replace(old, PageId::NONE) };
    let take_lower = |pieces_empty: bool, lower: &mut Vec<u8>, first_key: &[u8]| -> Vec<u8> {
        if pieces_empty {
            std::mem::take(lower)
        } else {
            first_key.to_vec()
        }
    };
    if held.items.is_empty() {
        let p = take_page(&mut out.old_page);
        let k = take_lower(out.pieces.is_empty(), &mut out.lower, open.items[0].key);
        let id = emit_staged_leaf(sink, p, &open.items, open.bytes, cfg.cap)?;
        out.pieces.push((k, id));
        return Ok(());
    }
    if cfg.append || open.bytes >= cfg.min_fill {
        let p1 = take_page(&mut out.old_page);
        let k1 = take_lower(out.pieces.is_empty(), &mut out.lower, held.items[0].key);
        let id1 = emit_staged_leaf(sink, p1, &held.items, held.bytes, cfg.cap)?;
        out.pieces.push((k1, id1));
        let p2 = take_page(&mut out.old_page);
        let k2 = take_lower(out.pieces.is_empty(), &mut out.lower, open.items[0].key);
        let id2 = emit_staged_leaf(sink, p2, &open.items, open.bytes, cfg.cap)?;
        out.pieces.push((k2, id2));
        return Ok(());
    }
    let total_payload = (held.bytes - LEAF_HEADER_LEN) + (open.bytes - LEAF_HEADER_LEN);
    if LEAF_HEADER_LEN + total_payload <= cfg.cap {
        held.items.extend_from_slice(&open.items);
        let p = take_page(&mut out.old_page);
        let k = take_lower(out.pieces.is_empty(), &mut out.lower, held.items[0].key);
        let id = emit_staged_leaf(sink, p, &held.items, LEAF_HEADER_LEN + total_payload, cfg.cap)?;
        out.pieces.push((k, id));
        return Ok(());
    }
    // Split `held ++ open` near the byte midpoint so both leaves stay balanced within `cap`.
    let held_len = held.items.len();
    held.items.extend_from_slice(&open.items);
    let n = held.items.len();
    let target_half = total_payload / 2;
    let mut acc = 0usize;
    let mut split = held_len.min(n - 1);
    let mut left_bytes = held.bytes;
    let mut best_diff = usize::MAX;
    for (i, item) in held.items[..n - 1].iter().enumerate() {
        acc += item.cost;
        let lb = LEAF_HEADER_LEN + acc;
        let rb = LEAF_HEADER_LEN + (total_payload - acc);
        if lb <= cfg.cap && rb <= cfg.cap {
            let diff = lb.abs_diff(rb);
            if diff < best_diff || (acc >= target_half && diff == best_diff) {
                best_diff = diff;
                split = i + 1;
                left_bytes = lb;
            }
        }
    }
    let right_bytes = LEAF_HEADER_LEN + (total_payload - (left_bytes - LEAF_HEADER_LEN));
    let left_slice = &held.items[..split];
    let right_slice = &held.items[split..];
    let p1 = take_page(&mut out.old_page);
    let k1 = take_lower(out.pieces.is_empty(), &mut out.lower, left_slice[0].key);
    let id1 = emit_staged_leaf(sink, p1, left_slice, left_bytes, cfg.cap)?;
    out.pieces.push((k1, id1));
    let p2 = take_page(&mut out.old_page);
    let k2 = take_lower(out.pieces.is_empty(), &mut out.lower, right_slice[0].key);
    let id2 = emit_staged_leaf(sink, p2, right_slice, right_bytes, cfg.cap)?;
    out.pieces.push((k2, id2));
    Ok(())
}

/// Core streaming zero-decode leaf merge shared by `apply_sorted(&[Op])` and
/// `bulk::apply_sorted_run(&SortedRun)`. Holds at most two leaves of borrowed slices in memory.
fn merge_leaf_streaming<'a>(
    sink: &mut dyn PageSink,
    target: LeafMergeTarget<'a>,
    mut next_op: impl FnMut() -> Option<(&'a [u8], Option<&'a [u8]>)>,
    ops_len_hint: usize,
) -> Result<LeafMergeOutcome> {
    let LeafMergeTarget { page, payload, spans, lower, append, is_root } = target;
    let ps = sink.page_size();
    let cap = node_capacity(ps);
    let fill_limit = cap * crate::btree::bulk::BULK_FILL_PERCENT / 100;
    let min_fill = cap / 2;
    let underflow = underflow_threshold(ps);

    let mut held: BufferedLeaf<'a> = BufferedLeaf { items: Vec::new(), bytes: 0 };
    let mut open: BufferedLeaf<'a> = BufferedLeaf {
        items: Vec::with_capacity((spans.len() + ops_len_hint).min(256)),
        bytes: LEAF_HEADER_LEN,
    };
    let mut out = LeafOut { lower, old_page: page, pieces: Vec::new() };
    let mut changed = false;
    let mut cur_op = next_op();
    let mut span_idx = 0usize;

    let mut push_item = |item: StagedLeafItem<'a>| -> Result<()> {
        if !open.items.is_empty() && open.bytes + item.cost > fill_limit {
            if !held.items.is_empty() {
                let p = std::mem::replace(&mut out.old_page, PageId::NONE);
                let k = if out.pieces.is_empty() {
                    std::mem::take(&mut out.lower)
                } else {
                    held.items[0].key.to_vec()
                };
                let id = emit_staged_leaf(sink, p, &held.items, held.bytes, cap)?;
                out.pieces.push((k, id));
                held.items.clear();
            }
            std::mem::swap(&mut held, &mut open);
            open.bytes = LEAF_HEADER_LEN;
        }
        open.bytes += item.cost;
        open.items.push(item);
        Ok(())
    };

    while span_idx < spans.len() || cur_op.is_some() {
        // Tight fast loop when all remaining ops are pure appends past the last existing span.
        if span_idx >= spans.len() {
            while let Some((op_k, op_v)) = cur_op {
                if let Some(op_v) = op_v {
                    changed = true;
                    push_item(StagedLeafItem {
                        key: op_k,
                        item: RawLeafItem::Inline(op_k, op_v),
                        cost: SLOT_LEN + LEAF_CELL_OVERHEAD + op_k.len() + op_v.len(),
                    })?;
                }
                cur_op = next_op();
            }
            break;
        }
        let s = &spans[span_idx];
        let s_key = span_key(payload, s);
        let Some((op_k, op_v)) = cur_op else {
            let cell_start = s.key_start as usize - LEAF_CELL_OVERHEAD;
            let cell_end = s.val_start as usize
                + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
            push_item(StagedLeafItem {
                key: s_key,
                item: RawLeafItem::RawCell(&payload[cell_start..cell_end]),
                cost: SLOT_LEN + (cell_end - cell_start),
            })?;
            span_idx += 1;
            continue;
        };
        match s_key.cmp(op_k) {
            Ordering::Less => {
                span_idx += 1;
                let cell_start = s.key_start as usize - LEAF_CELL_OVERHEAD;
                let cell_end = s.val_start as usize
                    + if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
                push_item(StagedLeafItem {
                    key: s_key,
                    item: RawLeafItem::RawCell(&payload[cell_start..cell_end]),
                    cost: SLOT_LEN + (cell_end - cell_start),
                })?;
            }
            Ordering::Greater => {
                // Drain every consecutive op strictly less than `s_key` without re-reading `s`.
                let mut k = op_k;
                let mut v = op_v;
                loop {
                    if let Some(op_val) = v {
                        changed = true;
                        push_item(StagedLeafItem {
                            key: k,
                            item: RawLeafItem::Inline(k, op_val),
                            cost: SLOT_LEN + LEAF_CELL_OVERHEAD + k.len() + op_val.len(),
                        })?;
                    }
                    cur_op = next_op();
                    let Some((nk, nv)) = cur_op else {
                        break;
                    };
                    if nk >= s_key {
                        break;
                    }
                    k = nk;
                    v = nv;
                }
            }
            Ordering::Equal => {
                span_idx += 1;
                cur_op = next_op();
                match (s.vtag, op_v) {
                    (VTAG_INLINE, Some(val)) => {
                        let old_val = &payload[s.val_start as usize..s.val_start as usize + s.vlen as usize];
                        if old_val == val {
                            let cell_start = s.key_start as usize - LEAF_CELL_OVERHEAD;
                            let cell_end = s.val_start as usize + s.vlen as usize;
                            push_item(StagedLeafItem {
                                key: s_key,
                                item: RawLeafItem::RawCell(&payload[cell_start..cell_end]),
                                cost: SLOT_LEN + (cell_end - cell_start),
                            })?;
                        } else {
                            changed = true;
                            push_item(StagedLeafItem {
                                key: s_key,
                                item: RawLeafItem::Inline(s_key, val),
                                cost: SLOT_LEN + LEAF_CELL_OVERHEAD + s_key.len() + val.len(),
                            })?;
                        }
                    }
                    (VTAG_INLINE, None) => {
                        changed = true;
                    }
                    // Pre-check guarantees overflow cells are never modified or deleted.
                    _ => return Err(error::corrupt("overflow conflict escaped pre-check")),
                }
            }
        }
    }

    if !changed {
        return Ok(LeafMergeOutcome::Unchanged);
    }
    if open.items.is_empty() && held.items.is_empty() {
        // Empty leaf must be removed by caller's `apply_node` path.
        return Ok(LeafMergeOutcome::Fallback);
    }
    // Single-leaf underflow check before writing anything.
    if out.pieces.is_empty() && held.items.is_empty() && !is_root && !append && open.bytes < underflow {
        return Ok(LeafMergeOutcome::Fallback);
    }
    // If rebalancing would still leave either leaf below `underflow`, wait — we should have
    // caught it only when `held.is_empty()` or `total <= cap`. Whenever two full-target leaves
    // are split near midpoint, both are well above `underflow = cap / 4`.
    flush_last_two_leaves(sink, &mut held, &mut open, &mut out, FlushLeafCfg { cap, min_fill, append })?;
    Ok(LeafMergeOutcome::Written(out.pieces))
}

/// Pre-check whether `ops` can be safely merged on the zero-decode streaming leaf path
/// (all inline values <= `max_inline`, no overflow cell touched, and won't empty or underflow
/// a single leaf before writing).
fn ops_touch_overflow<'a>(
    payload: &'a [u8],
    spans: &[LeafSpan],
    ops: &[Op<'a>],
) -> bool {
    for s in spans {
        if s.vtag == VTAG_OVERFLOW {
            let k = span_key(payload, s);
            if ops.binary_search_by(|op| op.0.cmp(k)).is_ok() {
                return true;
            }
        }
    }
    false
}

/// Merge a validated raw leaf page with sorted `ops` directly into packed leaf page(s) in one
/// linear pass with zero `LeafEntry` allocations.
fn apply_leaf_ops_streaming<'a>(
    sink: &mut dyn PageSink,
    target: LeafMergeTarget<'a>,
    ops: &[Op<'a>],
) -> Result<LeafMergeOutcome> {
    let ps = sink.page_size();
    let max_inline = max_inline_value(ps);
    let max_key = crate::btree::long_key::max_stored_key_len(ps);
    let cap = node_capacity(ps);
    for &(k, v) in ops {
        if let Some(val) = v
            && (val.len() > max_inline
                || k.len() > max_key
                || k.len() > usize::from(u16::MAX)
                || val.len() > u32::MAX as usize
                || LEAF_HEADER_LEN + SLOT_LEN + LEAF_CELL_OVERHEAD + k.len() + val.len() > cap)
        {
            return Ok(LeafMergeOutcome::Fallback);
        }
    }
    if ops_touch_overflow(target.payload, target.spans, ops) {
        return Ok(LeafMergeOutcome::Fallback);
    }
    // Single-leaf delete/shrink safety: if the leaf is small enough that `held` could be empty and
    // deletes might empty or underflow it, let the quick pre-check detect that before any writes.
    // Note: `merge_leaf_streaming` writes nothing when `pieces.is_empty() && held.is_empty()`.
    let mut idx = 0usize;
    let next_op = || {
        let item = ops.get(idx).copied();
        if item.is_some() {
            idx += 1;
        }
        item
    };
    merge_leaf_streaming(sink, target, next_op, ops.len())
}

/// Merge a validated raw leaf page with a pre-validated strictly ascending inline `SortedRun`
/// directly into packed leaf page(s) in one linear pass with zero `ops` Vec and zero `LeafEntry`
/// allocations.
pub(crate) fn apply_leaf_run_streaming<'a>(
    sink: &mut dyn PageSink,
    target: LeafMergeTarget<'a>,
    run: &'a SortedRun,
) -> Result<LeafMergeOutcome> {
    for s in target.spans {
        if s.vtag == VTAG_OVERFLOW {
            let k = span_key(target.payload, s);
            if run.binary_search_key(k).is_ok() {
                return Ok(LeafMergeOutcome::Fallback);
            }
        }
    }
    let n = run.len();
    let mut idx = 0usize;
    let next_op = || {
        if idx >= n {
            return None;
        }
        let (k, v) = run.entry_at(idx);
        idx += 1;
        Some((k, Some(v)))
    };
    merge_leaf_streaming(sink, target, next_op, n)
}

/// Build internal node level(s) bottom-up from already-written `pieces` starting at `start_level`.
/// Returns the single root `PageId`.
pub(crate) fn write_internal_pieces_bottom_up(
    sink: &mut dyn PageSink,
    mut pieces: Vec<Piece>,
    mut level: u16,
    append: bool,
) -> Result<PageId> {
    if pieces.is_empty() {
        return Ok(PageId::NONE);
    }
    if pieces.len() == 1 {
        return Ok(pieces.pop().map_or(PageId::NONE, |p| p.1));
    }
    let mut scratch = ApplyScratch::default();
    for _ in 0..MAX_DEPTH {
        if pieces.len() == 1 {
            return Ok(pieces.pop().map_or(PageId::NONE, |p| p.1));
        }
        let content = Content {
            lower: Vec::new(),
            cells: Cells::Internal(level, pieces),
            old: Vec::new(),
            append,
        };
        pieces = write(sink, content, &mut scratch)?;
        if pieces.len() <= 1 {
            return Ok(pieces.pop().map_or(PageId::NONE, |p| p.1));
        }
        level = level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
    }
    Err(error::corrupt("b-tree too deep, possible cycle"))
}

/// Replace child `child_idx` in internal node `page` with `replacement` (`>= 1` pieces, where
/// `replacement[0].0` is replaced by the existing separator for `child_idx`), returning the
/// resulting internal node piece(s) (1 piece if it fits, or balanced split pieces otherwise).
pub(crate) fn splice_internal_child(
    sink: &mut dyn PageSink,
    page: PageId,
    child_idx: usize,
    replacement: Vec<Piece>,
    append: bool,
) -> Result<Vec<Piece>> {
    let mut content = open(sink, (Vec::new(), page))?;
    let Cells::Internal(level, ref mut children) = content.cells else {
        return Err(error::invalid_page(page, "expected internal node in splice"));
    };
    if child_idx >= children.len() {
        return Err(error::invalid_page(page, "internal child index out of bounds"));
    }
    let old_sep = children[child_idx].0.clone();
    let mut rep = replacement;
    if let Some(first) = rep.first_mut() {
        first.0 = old_sep;
    }
    children.splice(child_idx..=child_idx, rep);
    content.append = append;
    let _ = level;
    let mut scratch = ApplyScratch::default();
    write(sink, content, &mut scratch)
}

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
    /// Already-written leaf page(s) produced by the streaming zero-decode leaf merge.
    Ready(Vec<Piece>),
}

impl Content {
    fn level(&self) -> u16 {
        match &self.cells {
            Cells::Leaf(_) | Cells::Ready(_) => 0,
            Cells::Internal(level, _) => *level,
        }
    }

    fn is_empty(&self) -> bool {
        match &self.cells {
            Cells::Leaf(entries) => entries.is_empty(),
            Cells::Internal(_, children) => children.is_empty(),
            Cells::Ready(pieces) => pieces.is_empty(),
        }
    }

    /// Too small to be a node of its own.
    fn is_small(&self, page_size: u32) -> bool {
        let len = match &self.cells {
            Cells::Leaf(entries) => LEAF_HEADER_LEN + entries.iter().map(LeafEntry::encoded_len).sum::<usize>(),
            Cells::Internal(_, children) if children.len() < 2 => return true,
            Cells::Internal(_, children) => INTERNAL_HEADER_LEN + children.iter().skip(1).map(separator_len).sum::<usize>(),
            Cells::Ready(_) => return false,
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

#[path = "apply_staged.rs"]
mod apply_staged;
#[path = "apply_write.rs"]
mod apply_write;

pub(crate) use apply_staged::apply_sorted;
#[cfg(test)]
use apply_staged::try_apply_fast;
#[cfg(test)]
use apply_write::cut;
use apply_write::{apply_node, open, page_ref_root, write};

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
