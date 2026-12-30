//! Batch application and bottom-up bulk build. Lease STO-10.
#[allow(unused_imports)]
use crate::btree::long_key::max_stored_key_len;
use crate::btree::node::{
    decode_node, encode_inline_leaf, encode_node, internal_cell_at, internal_child_for_header,
    internal_header, internal_spans, leaf_cell_at, leaf_header, leaf_spans, leaf_spans_into,
    max_inline_value, node_capacity, patch_internal_child_at, span_key, underflow_threshold,
    InternalEntry, InternalNode, LeafEntry, LeafNode, LeafValue, Node, INTERNAL_CELL_OVERHEAD,
    INTERNAL_HEADER_LEN, LEAF_CELL_OVERHEAD, LEAF_HEADER_LEN, SLOT_LEN, VTAG_INLINE,
};
#[allow(unused_imports)]
use crate::btree::{delete::delete_sorted, insert::put, overflow::write_overflow};
use crate::batch::{SortedRun, WriteBatch};
use crate::error;
use crate::format::consts::PageKind;
use crate::pager::{PageSink, PageSource};
use pgarbor_common::{PageId, PgError, Result};

// CONTRACT
/// Leaf/internal fill target for bulk builds: nodes are closed when adding the next entry would
/// exceed `BULK_FILL_PERCENT`% of `node_capacity` (PG btree leaf fillfactor default is 90).
pub const BULK_FILL_PERCENT: usize = 90;

/// From this many operations on, a batch is applied in one walk of the tree.
const ONE_WALK_MIN: usize = 2;

/// Stack buffer size for small batches routed through `apply_sorted` without a heap allocation.
const STACK_OPS_MAX: usize = 16;

/// From this many strictly ascending inserts past the current max key, build a bottom-up subtree
/// and splice it onto the right edge of the existing tree in O(height) writes.
const SUBTREE_SPLICE_MIN: usize = 256;

fn check_sizes(page_size: u32, ops: &[(&[u8], Option<&[u8]>)]) -> Result<()> {
    let max_key = max_stored_key_len(page_size);
    for (key, value) in ops {
        let Some(value) = value else { continue };
        if key.len() > max_key {
            return Err(error::key_too_large(key.len(), max_key));
        }
        if value.len() as u64 > u32::MAX as u64 {
            return Err(error::value_too_large(value.len(), u32::MAX as u64));
        }
    }
    Ok(())
}

/// Return the maximum key currently in `root`, or `None` if `root` is empty.
fn max_key_in(src: &dyn PageSource, root: PageId) -> Result<Option<Vec<u8>>> {
    if root.is_none() {
        return Ok(None);
    }
    let mut id = root;
    for _ in 0..64 {
        let page = src.read_page(id)?;
        match page.kind {
            PageKind::Leaf => {
                let (nkeys, slots_end) = leaf_header(id, &page.payload)?;
                if nkeys == 0 {
                    return Ok(None);
                }
                let span = leaf_cell_at(id, &page.payload, slots_end, nkeys - 1, page.payload.len() <= u32::MAX as usize)?;
                return Ok(Some(span_key(&page.payload, &span).to_vec()));
            }
            PageKind::Internal => {
                let (_level, _first_child, nkeys, slots_end) = internal_header(id, &page.payload)?;
                let (last_child, _, _) = internal_cell_at(id, &page.payload, slots_end, nkeys - 1)?;
                id = last_child;
            }
            _ => return Err(error::invalid_page(id, "expected a b-tree node")),
        }
    }
    Err(error::invalid_page(id, "b-tree too deep, possible cycle"))
}

/// Return `(level, first_key)` of a non-empty tree root.
fn tree_meta(src: &dyn PageSource, root: PageId) -> Result<(u16, Vec<u8>)> {
    let page = src.read_page(root)?;
    let (level, mut id) = match page.kind {
        PageKind::Leaf => {
            let (nkeys, slots_end) = leaf_header(root, &page.payload)?;
            if nkeys == 0 {
                return Err(error::invalid_page(root, "empty leaf in subtree splice"));
            }
            let span = leaf_cell_at(root, &page.payload, slots_end, 0, page.payload.len() <= u32::MAX as usize)?;
            return Ok((0, span_key(&page.payload, &span).to_vec()));
        }
        PageKind::Internal => {
            let (lvl, first_child, _nkeys, _slots_end) = internal_header(root, &page.payload)?;
            (lvl, first_child)
        }
        _ => return Err(error::invalid_page(root, "expected a b-tree node")),
    };
    drop(page);
    for _ in 0..64 {
        let p = src.read_page(id)?;
        match p.kind {
            PageKind::Leaf => {
                let (nkeys, slots_end) = leaf_header(id, &p.payload)?;
                if nkeys == 0 {
                    return Err(error::invalid_page(id, "empty leaf in subtree splice"));
                }
                let span = leaf_cell_at(id, &p.payload, slots_end, 0, p.payload.len() <= u32::MAX as usize)?;
                return Ok((level, span_key(&p.payload, &span).to_vec()));
            }
            PageKind::Internal => {
                let (_lvl, first_child, _nkeys, _slots_end) = internal_header(id, &p.payload)?;
                id = first_child;
            }
            _ => return Err(error::invalid_page(id, "expected a b-tree node")),
        }
    }
    Err(error::invalid_page(id, "b-tree too deep, possible cycle"))
}

/// Splice `right` (level `right_level`, strictly greater than every key in `left`) onto the
/// right edge of `left` (level `left_level`) in O(height) writes.
fn join_right(
    sink: &mut dyn PageSink,
    left: PageId,
    left_level: u16,
    right: PageId,
    right_level: u16,
    right_first_key: Vec<u8>,
) -> Result<PageId> {
    let ps = sink.page_size();
    let cap = node_capacity(ps);
    if left_level == right_level {
        let new_root = InternalNode {
            level: left_level
                .checked_add(1)
                .ok_or_else(|| error::corrupt("b-tree level overflow"))?,
            first_child: left,
            entries: vec![InternalEntry { key: right_first_key, child: right }],
        };
        let (kind, payload) = encode_node(&Node::Internal(new_root), ps)?;
        return sink.write_new(kind, payload);
    }
    if left_level > right_level {
        let (new_left, split) =
            append_right_spine(sink, left, left_level, right, right_level, right_first_key, cap)?;
        return match split {
            None => Ok(new_left),
            Some((sep, extra)) => {
                let new_root = InternalNode {
                    level: left_level
                        .checked_add(1)
                        .ok_or_else(|| error::corrupt("b-tree level overflow"))?,
                    first_child: new_left,
                    entries: vec![InternalEntry { key: sep, child: extra }],
                };
                let (kind, payload) = encode_node(&Node::Internal(new_root), ps)?;
                sink.write_new(kind, payload)
            }
        };
    }
    // right_level > left_level: insert `left` onto the leftmost spine of `right`.
    let (new_right, split) =
        prepend_left_spine(sink, right, right_level, left, left_level, right_first_key, cap)?;
    match split {
        None => Ok(new_right),
        Some((sep, extra)) => {
            let new_root = InternalNode {
                level: right_level
                    .checked_add(1)
                    .ok_or_else(|| error::corrupt("b-tree level overflow"))?,
                first_child: new_right,
                entries: vec![InternalEntry { key: sep, child: extra }],
            };
            let (kind, payload) = encode_node(&Node::Internal(new_root), ps)?;
            sink.write_new(kind, payload)
        }
    }
}

type SpliceResult = (PageId, Option<(Vec<u8>, PageId)>);
type RangeVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<bool>;
type LeafRanges = Vec<(std::ops::Range<usize>, usize)>;

fn split_internal_node(
    sink: &mut dyn PageSink,
    old_id: PageId,
    level: u16,
    first_child: PageId,
    mut entries: Vec<InternalEntry>,
    cap: usize,
) -> Result<SpliceResult> {
    let ps = sink.page_size();
    let node = InternalNode { level, first_child, entries };
    if node.encoded_len() <= cap {
        let (kind, payload) = encode_node(&Node::Internal(node), ps)?;
        let id = sink.cow_write(old_id, kind, payload)?;
        return Ok((id, None));
    }
    entries = node.entries;
    let sizes: Vec<usize> = entries.iter().map(InternalEntry::encoded_len).collect();
    let mid = crate::btree::delete::pick_split(&sizes, INTERNAL_HEADER_LEN, cap, 1, &|_| true)
        .ok_or_else(|| PgError::internal("internal node split failed during subtree splice"))?;
    let mut right_entries = entries.split_off(mid);
    let promoted = right_entries.remove(0);
    let left_node = InternalNode { level, first_child, entries };
    let right_node = InternalNode { level, first_child: promoted.child, entries: right_entries };
    let (lk, lp) = encode_node(&Node::Internal(left_node), ps)?;
    let (rk, rp) = encode_node(&Node::Internal(right_node), ps)?;
    let left_id = sink.cow_write(old_id, lk, lp)?;
    let right_id = sink.write_new(rk, rp)?;
    Ok((left_id, Some((promoted.key, right_id))))
}

fn append_right_spine(
    sink: &mut dyn PageSink,
    page: PageId,
    level: u16,
    right: PageId,
    right_level: u16,
    right_first_key: Vec<u8>,
    cap: usize,
) -> Result<SpliceResult> {
    let pg = sink.read_page(page)?;
    let Node::Internal(mut node) = decode_node(&pg)? else {
        return Err(error::invalid_page(page, "expected internal node in subtree splice"));
    };
    drop(pg);
    if level == right_level + 1 {
        node.entries.push(InternalEntry { key: right_first_key, child: right });
        return split_internal_node(sink, page, level, node.first_child, node.entries, cap);
    }
    let last_idx = node.num_children() - 1;
    let child_id = node.child_at(last_idx);
    let (new_child, split) =
        append_right_spine(sink, child_id, level - 1, right, right_level, right_first_key, cap)?;
    node.set_child(last_idx, new_child);
    if let Some((sep, extra)) = split {
        node.entries.push(InternalEntry { key: sep, child: extra });
    }
    split_internal_node(sink, page, level, node.first_child, node.entries, cap)
}

fn prepend_left_spine(
    sink: &mut dyn PageSink,
    page: PageId,
    level: u16,
    left: PageId,
    left_level: u16,
    right_first_key: Vec<u8>,
    cap: usize,
) -> Result<SpliceResult> {
    let pg = sink.read_page(page)?;
    let Node::Internal(mut node) = decode_node(&pg)? else {
        return Err(error::invalid_page(page, "expected internal node in subtree splice"));
    };
    drop(pg);
    if level == left_level + 1 {
        let old_first = node.first_child;
        node.first_child = left;
        node.entries.insert(0, InternalEntry { key: right_first_key, child: old_first });
        return split_internal_node(sink, page, level, node.first_child, node.entries, cap);
    }
    let child_id = node.first_child;
    let (new_child, split) =
        prepend_left_spine(sink, child_id, level - 1, left, left_level, right_first_key, cap)?;
    node.first_child = new_child;
    if let Some((sep, extra)) = split {
        node.entries.insert(0, InternalEntry { key: sep, child: extra });
    }
    split_internal_node(sink, page, level, node.first_child, node.entries, cap)
}

/// Build a new tree from strictly ascending borrowed `(key, value)` slices without extra copying.
pub fn build_from_sorted_slices(sink: &mut dyn PageSink, items: &[(&[u8], &[u8])]) -> Result<PageId> {
    let mut it = items.iter().map(|(k, v)| Ok((k.to_vec(), v.to_vec())));
    build_from_sorted(sink, &mut it)
}

/// Try to apply a large append-only batch by building a fresh bottom-up B+tree subtree and
/// splicing it onto the right edge of `root` in O(height) writes. Returns `Ok(None)` if the batch
/// does not strictly follow `root`'s maximum key or if either tree is a single small leaf.
fn try_splice_right_batch(sink: &mut dyn PageSink, root: PageId, batch: &WriteBatch) -> Result<Option<PageId>> {
    let Some((first_key, _)) = batch.iter().next() else {
        return Ok(Some(root));
    };
    let Some(max_existing) = max_key_in(&*sink, root)? else {
        return Ok(None);
    };
    if first_key <= max_existing.as_slice() {
        return Ok(None);
    }
    let (left_level, _) = tree_meta(&*sink, root)?;
    if left_level == 0 {
        let pg = sink.read_page(root)?;
        if pg.payload.len() < underflow_threshold(sink.page_size()) {
            return Ok(None);
        }
    }
    let mut items = batch.iter().map(|(k, v)| -> Result<(Vec<u8>, Vec<u8>)> {
        match v {
            Some(v) => Ok((k.to_vec(), v.to_vec())),
            None => Err(PgError::internal("bulk splice fast path received a delete")),
        }
    });
    let right = build_from_sorted(sink, &mut items)?;
    if right.is_none() {
        return Ok(Some(root));
    }
    let (right_level, right_first_key) = tree_meta(&*sink, right)?;
    if right_level == 0 {
        let pg = sink.read_page(right)?;
        if pg.payload.len() < underflow_threshold(sink.page_size()) {
            sink.release_page(right)?;
            return Ok(None);
        }
    }
    Ok(Some(join_right(sink, root, left_level, right, right_level, right_first_key)?))
}

/// Count keys in the half-open range `[start, end)` by walking internal nodes and leaf headers
/// without decoding tuples or allocating per-key buffers.
pub fn count_range(src: &dyn PageSource, root: PageId, start: &[u8], end: &[u8]) -> Result<u64> {
    if root.is_none() || start >= end {
        return Ok(0);
    }
    count_range_rec(src, root, None, false, start, end, 0)
}

fn count_range_rec(
    src: &dyn PageSource,
    id: PageId,
    expect_level: Option<u16>,
    all_inside: bool,
    start: &[u8],
    end: &[u8],
    depth: usize,
) -> Result<u64> {
    if depth > 64 {
        return Err(error::invalid_page(id, "b-tree too deep, possible cycle"));
    }
    let page = src.read_page(id)?;
    match page.kind {
        PageKind::Leaf => {
            if expect_level.is_some_and(|e| e != 0) {
                return Err(error::invalid_page(id, "expected internal node at non-zero level"));
            }
            if all_inside {
                if page.payload.len() < LEAF_HEADER_LEN {
                    return Err(error::invalid_page(id, "truncated leaf node header"));
                }
                let nkeys = u16::from_le_bytes([page.payload[0], page.payload[1]]) as usize;
                let level = u16::from_le_bytes([page.payload[2], page.payload[3]]);
                if level != 0 || page.payload.len() < LEAF_HEADER_LEN + SLOT_LEN * nkeys {
                    return Err(error::invalid_page(id, "invalid leaf node header"));
                }
                return Ok(nkeys as u64);
            }
            let spans = leaf_spans(id, &page.payload)?;
            if spans.is_empty() {
                return Ok(0);
            }
            let first = span_key(&page.payload, &spans[0]);
            let last = span_key(&page.payload, &spans[spans.len() - 1]);
            if last < start || first >= end {
                return Ok(0);
            }
            if first >= start && last < end {
                return Ok(spans.len() as u64);
            }
            let lo = spans.partition_point(|s| span_key(&page.payload, s) < start);
            let hi = spans.partition_point(|s| span_key(&page.payload, s) < end);
            Ok(hi.saturating_sub(lo) as u64)
        }
        PageKind::Internal => {
            let (level, first_child, spans) = internal_spans(id, &page.payload)?;
            if level == 0 || expect_level.is_some_and(|e| e != level) {
                return Err(error::invalid_page(id, "internal node level mismatch"));
            }
            let child_level = level - 1;
            let mut total = 0u64;
            if all_inside {
                total += count_range_rec(src, first_child, Some(child_level), true, start, end, depth + 1)?;
                for span in &spans {
                    total += count_range_rec(src, span.child, Some(child_level), true, start, end, depth + 1)?;
                }
                return Ok(total);
            }
            let n = spans.len();
            let sep_key = |s: &crate::btree::node::InternalSpan| -> &[u8] {
                &page.payload[s.key_start as usize..(s.key_start + s.key_len) as usize]
            };
            // Skip children whose entire routing interval lies outside `[start, end)`.
            let first_lo = None::<&[u8]>;
            let first_hi = spans.first().map(sep_key);
            if !first_hi.is_some_and(|h| h <= start) {
                let inside = first_lo.is_some_and(|l| l >= start) && first_hi.is_some_and(|h| h <= end);
                total += count_range_rec(src, first_child, Some(child_level), inside, start, end, depth + 1)?;
            }
            for i in 0..n {
                let child_lo = sep_key(&spans[i]);
                if child_lo >= end {
                    break;
                }
                let child_hi = spans.get(i + 1).map(sep_key);
                if child_hi.is_some_and(|h| h <= start) {
                    continue;
                }
                let inside = child_lo >= start && child_hi.is_some_and(|h| h <= end);
                total += count_range_rec(src, spans[i].child, Some(child_level), inside, start, end, depth + 1)?;
            }
            Ok(total)
        }
        _ => Err(error::invalid_page(id, "expected a b-tree node")),
    }
}

/// Visit every inline `(key, value)` entry in half-open `[start, end)` directly from leaf page
/// payloads with zero per-row heap allocations. Returns `Ok(true)` if the entire range was
/// visited, or `Ok(false)` if an overflow value was encountered or `f` returned `Ok(false)`.
pub fn for_each_range(
    src: &dyn PageSource,
    root: PageId,
    start: &[u8],
    end: &[u8],
    f: RangeVisitor<'_>,
) -> Result<bool> {
    if root.is_none() || start >= end {
        return Ok(true);
    }
    let ctx = ForEachCtx { src, start, end };
    for_each_range_rec(&ctx, root, None, false, 0, f)
}

fn leaf_cell_key_at(payload: &[u8], id: PageId, nkeys: usize, idx: usize) -> Result<&[u8]> {
    if idx >= nkeys {
        return Err(error::invalid_page(id, "leaf slot index out of bounds"));
    }
    let slot = LEAF_HEADER_LEN + SLOT_LEN * idx;
    let cell_off = u16::from_le_bytes([payload[slot], payload[slot + 1]]) as usize;
    let cell = payload
        .get(cell_off..cell_off + LEAF_CELL_OVERHEAD)
        .ok_or_else(|| error::invalid_page(id, "truncated leaf cell header"))?;
    let klen = u16::from_le_bytes([cell[0], cell[1]]) as usize;
    let kstart = cell_off + LEAF_CELL_OVERHEAD;
    let kend = kstart.checked_add(klen).ok_or_else(|| error::invalid_page(id, "leaf key length overflow"))?;
    payload.get(kstart..kend).ok_or_else(|| error::invalid_page(id, "truncated leaf key"))
}

fn leaf_lower_bound(payload: &[u8], id: PageId, nkeys: usize, target: &[u8]) -> Result<usize> {
    let mut lo = 0usize;
    let mut hi = nkeys;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if leaf_cell_key_at(payload, id, nkeys, mid)? < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

struct ForEachCtx<'a> {
    src: &'a dyn PageSource,
    start: &'a [u8],
    end: &'a [u8],
}

fn for_each_range_rec(
    ctx: &ForEachCtx<'_>,
    id: PageId,
    expect_level: Option<u16>,
    all_inside: bool,
    depth: usize,
    f: RangeVisitor<'_>,
) -> Result<bool> {
    let ForEachCtx { src, start, end } = *ctx;
    if depth > 64 {
        return Err(error::invalid_page(id, "b-tree too deep, possible cycle"));
    }
    let page = src.read_page(id)?;
    match page.kind {
        PageKind::Leaf => {
            if expect_level.is_some_and(|e| e != 0) {
                return Err(error::invalid_page(id, "expected internal node at non-zero level"));
            }
            let payload = page.payload.as_slice();
            if payload.len() < LEAF_HEADER_LEN {
                return Err(error::invalid_page(id, "truncated leaf node header"));
            }
            let nkeys = u16::from_le_bytes([payload[0], payload[1]]) as usize;
            let level = u16::from_le_bytes([payload[2], payload[3]]);
            let slots_end = LEAF_HEADER_LEN + SLOT_LEN * nkeys;
            if level != 0 || payload.len() < slots_end {
                return Err(error::invalid_page(id, "invalid leaf node header"));
            }
            if nkeys == 0 {
                return Ok(true);
            }
            let (lo, hi) = if all_inside {
                (0, nkeys)
            } else {
                let first = leaf_cell_key_at(payload, id, nkeys, 0)?;
                let last = leaf_cell_key_at(payload, id, nkeys, nkeys - 1)?;
                if last < start || first >= end {
                    return Ok(true);
                }
                if first >= start && last < end {
                    (0, nkeys)
                } else {
                    (leaf_lower_bound(payload, id, nkeys, start)?, leaf_lower_bound(payload, id, nkeys, end)?)
                }
            };
            let plen = payload.len();
            for idx in lo..hi {
                let slot = LEAF_HEADER_LEN + SLOT_LEN * idx;
                let cell_off = u16::from_le_bytes([payload[slot], payload[slot + 1]]) as usize;
                if cell_off + LEAF_CELL_OVERHEAD > plen {
                    return Err(error::invalid_page(id, "truncated leaf cell header"));
                }
                let klen = u16::from_le_bytes([payload[cell_off], payload[cell_off + 1]]) as usize;
                let vtag = payload[cell_off + 2];
                if vtag != VTAG_INLINE {
                    return Ok(false);
                }
                let vlen = u32::from_le_bytes([
                    payload[cell_off + 3],
                    payload[cell_off + 4],
                    payload[cell_off + 5],
                    payload[cell_off + 6],
                ]) as usize;
                let kstart = cell_off + LEAF_CELL_OVERHEAD;
                let Some(kend) = kstart.checked_add(klen) else {
                    return Err(error::invalid_page(id, "leaf key length overflow"));
                };
                let Some(vend) = kend.checked_add(vlen) else {
                    return Err(error::invalid_page(id, "leaf value length overflow"));
                };
                if vend > plen {
                    return Err(error::invalid_page(id, "truncated leaf cell body"));
                }
                if !f(&payload[kstart..kend], &payload[kend..vend])? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        PageKind::Internal => {
            let (level, first_child, spans) = internal_spans(id, &page.payload)?;
            if level == 0 || expect_level.is_some_and(|e| e != level) {
                return Err(error::invalid_page(id, "internal node level mismatch"));
            }
            let child_level = level - 1;
            if all_inside {
                if !for_each_range_rec(ctx, first_child, Some(child_level), true, depth + 1, f)? {
                    return Ok(false);
                }
                for span in &spans {
                    if !for_each_range_rec(ctx, span.child, Some(child_level), true, depth + 1, f)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            let n = spans.len();
            let sep_key = |s: &crate::btree::node::InternalSpan| -> &[u8] {
                &page.payload[s.key_start as usize..(s.key_start + s.key_len) as usize]
            };
            let first_hi = spans.first().map(sep_key);
            if !first_hi.is_some_and(|h| h <= start)
                && !for_each_range_rec(ctx, first_child, Some(child_level), false, depth + 1, f)?
            {
                return Ok(false);
            }
            for i in 0..n {
                let child_lo = sep_key(&spans[i]);
                if child_lo >= end {
                    break;
                }
                let child_hi = spans.get(i + 1).map(sep_key);
                if child_hi.is_some_and(|h| h <= start) {
                    continue;
                }
                let inside = child_lo >= start && child_hi.is_some_and(|h| h <= end);
                if !for_each_range_rec(ctx, spans[i].child, Some(child_level), inside, depth + 1, f)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Err(error::invalid_page(id, "expected a b-tree node")),
    }
}

#[path = "bulk_builder.rs"]
mod bulk_builder;
#[path = "bulk_run.rs"]
mod bulk_run;

pub use bulk_builder::build_from_sorted;
use bulk_builder::{Builder, Item};
pub use bulk_run::{apply_batch, apply_sorted_run, build_from_sorted_run};
#[cfg(test)]
use bulk_run::try_apply_run_single_leaf;

#[cfg(test)]
#[path = "bulk_tests.rs"]
mod tests;
