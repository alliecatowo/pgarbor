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
fn try_apply_run_single_leaf(sink: &mut dyn PageSink, root: PageId, run: &SortedRun) -> Result<Option<PageId>> {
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
        id,
        &leaf_payload.payload,
        &spans,
        Vec::new(),
        run,
        append,
        path.is_empty(),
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
        && *key_len <= u16::MAX as usize
        && *val_len <= u32::MAX as usize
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

// CONTRACT
/// Build a new tree from strictly ascending `(key, value)` items; returns its root (`NONE` for no
/// items). Streaming, O(height) memory: keep one open node per level; when a node is closed
/// (fill rule above; always >= 1 entry, and a single entry that alone exceeds the fill target is
/// still placed), write it with `sink.write_new` and push `(first_key, id)` into the parent
/// level (first child of a parent becomes `first_child`, later ones become separators with that
/// child's first key). At the end close all levels bottom-up; a level with exactly one node is
/// the root. Before closing the last node of a level, if it is below `underflow_threshold` and a
/// previous sibling exists, rebalance the last two nodes of that level by bytes (requires keeping
/// the previous closed node unwritten until its successor closes — "write one behind").
/// Values longer than `max_inline_value` go through `write_overflow`.
///
/// Errors: keys not strictly ascending → `PgError::internal("bulk build input keys are not
/// strictly ascending")`; key too long → `error::key_too_large`; item `Err` propagates.
pub fn build_from_sorted(
    sink: &mut dyn PageSink,
    items: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>,
) -> Result<PageId> {
    let page_size = sink.page_size();
    let max_key = max_stored_key_len(page_size);
    let max_inline = max_inline_value(page_size);
    let mut builder = Builder::new(page_size);
    for item in items {
        let (key, value) = item?;
        if let Some(prev) = builder.last_leaf_key()
            && key.as_slice() <= prev
        {
            return Err(PgError::internal("bulk build input keys are not strictly ascending"));
        }
        if key.len() > max_key {
            return Err(error::key_too_large(key.len(), max_key));
        }
        if value.len() as u64 > u32::MAX as u64 {
            return Err(error::value_too_large(value.len(), u32::MAX as u64));
        }
        let stored = if value.len() > max_inline {
            let first = write_overflow(sink, &value)?;
            LeafValue::Overflow { first, len: value.len() as u32 }
        } else {
            LeafValue::Inline(value)
        };
        builder.push(sink, 0, Item::Leaf(LeafEntry { key, value: stored }))?;
    }
    builder.finish(sink)
}

// ---------------------------------------------------------------------------------------------
// Private bulk-build machinery.
// ---------------------------------------------------------------------------------------------

/// Node kind of one builder level: level 0 holds leaf entries, higher levels hold child pointers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Leaf,
    Internal,
}

fn kind_of(lvl: usize) -> Kind {
    if lvl == 0 { Kind::Leaf } else { Kind::Internal }
}

fn header_len(kind: Kind) -> usize {
    match kind {
        Kind::Leaf => LEAF_HEADER_LEN,
        Kind::Internal => INTERNAL_HEADER_LEN,
    }
}

/// One item of an open or closed node. `Child.key` is the first key of the child subtree, which
/// becomes the separator in the parent (and is also the first key of the child's node).
enum Item {
    Leaf(LeafEntry),
    Child { key: Vec<u8>, id: PageId },
}

impl Item {
    fn key(&self) -> &[u8] {
        match self {
            Item::Leaf(e) => e.key.as_slice(),
            Item::Child { key, .. } => key.as_slice(),
        }
    }

    /// Cell plus slot bytes as they appear in the encoded node.
    fn encoded_len(&self) -> usize {
        match self {
            Item::Leaf(e) => e.encoded_len(),
            Item::Child { key, .. } => SLOT_LEN + INTERNAL_CELL_OVERHEAD + key.len(),
        }
    }
}

/// Bytes an item adds to its node. The first child of an internal node is the leftmost pointer,
/// which is already covered by the node header and costs nothing.
fn cost(kind: Kind, first: bool, item: &Item) -> usize {
    match kind {
        Kind::Internal if first => 0,
        _ => item.encoded_len(),
    }
}

/// Encode `items` as one node of level `lvl` and write it as a new page.
fn write_items(sink: &mut dyn PageSink, lvl: usize, items: Vec<Item>, page_size: u32) -> Result<PageId> {
    let node = match kind_of(lvl) {
        Kind::Leaf => {
            let mut entries = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Item::Leaf(e) => entries.push(e),
                    Item::Child { .. } => {
                        return Err(PgError::internal("bulk build leaf level holds child pointers"));
                    }
                }
            }
            Node::Leaf(LeafNode { entries })
        }
        Kind::Internal => {
            let level = u16::try_from(lvl)
                .map_err(|_| PgError::internal("bulk build exceeds maximum b-tree height"))?;
            let mut first_child = PageId::NONE;
            let mut entries = Vec::with_capacity(items.len().saturating_sub(1));
            for (i, item) in items.into_iter().enumerate() {
                match item {
                    Item::Child { key, id } => {
                        if i == 0 {
                            first_child = id;
                        } else {
                            entries.push(InternalEntry { key, child: id });
                        }
                    }
                    Item::Leaf(_) => {
                        return Err(PgError::internal("bulk build internal level holds leaf entries"));
                    }
                }
            }
            if first_child.is_none() {
                return Err(PgError::internal("bulk build closed an empty internal node"));
            }
            Node::Internal(InternalNode { level, first_child, entries })
        }
    };
    let (kind, payload) = encode_node(&node, page_size)?;
    sink.write_new(kind, payload)
}

/// Byte sizes of the two nodes produced by splitting `all` before index `s`. Internal nodes do not
/// pay for their first child (it lives in the header), so the right node's first item is free too.
fn split_sizes(kind: Kind, head: usize, prefix: &[usize], s: usize) -> (usize, usize) {
    let n = prefix.len() - 1;
    match kind {
        Kind::Leaf => (head + prefix[s], head + prefix[n] - prefix[s]),
        Kind::Internal => (head + prefix[s] - prefix[1], head + prefix[n] - prefix[s + 1]),
    }
}

/// Rebalance two adjacent nodes given as their concatenated items. Returns one node when everything
/// fits in a single node (the merge keeps the last node at least half full), otherwise two nodes
/// split at the byte-balanced boundary. Internal nodes keep at least two children each.
fn rebalance(kind: Kind, mut all: Vec<Item>, page_size: u32) -> Result<(Vec<Item>, Option<Vec<Item>>)> {
    let cap = node_capacity(page_size);
    let head = header_len(kind);
    let n = all.len();
    if n < 2 {
        return Ok((all, None));
    }
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0usize);
    for item in &all {
        let next = prefix[prefix.len() - 1] + item.encoded_len();
        prefix.push(next);
    }
    let merged = match kind {
        Kind::Leaf => head + prefix[n],
        Kind::Internal => head + prefix[n] - prefix[1],
    };
    if merged <= cap {
        return Ok((all, None));
    }
    let (lo, hi) = match kind {
        Kind::Leaf => (1, n - 1),
        Kind::Internal => (2, n.saturating_sub(2)),
    };
    let mut best: Option<(usize, usize)> = None;
    for s in lo..=hi {
        let (left, right) = split_sizes(kind, head, &prefix, s);
        let diff = left.abs_diff(right);
        if best.is_none_or(|(d, _)| diff < d) {
            best = Some((diff, s));
        }
    }
    let Some((_, s)) = best else {
        return Err(PgError::internal("bulk build could not balance adjacent nodes"));
    };
    let (left, right) = split_sizes(kind, head, &prefix, s);
    if left > cap || right > cap {
        return Err(PgError::internal("bulk build could not balance adjacent nodes"));
    }
    let right_items = all.split_off(s);
    Ok((all, Some(right_items)))
}

/// Open node and closed-but-unwritten node of one level.
struct Level {
    /// The node currently being filled.
    open: Vec<Item>,
    /// Encoded length of `open` (header included).
    open_bytes: usize,
    /// The most recently closed node. It is written only when its successor closes or at finish,
    /// so the last two nodes of a level can still be rebalanced.
    held: Option<Vec<Item>>,
}

struct Builder {
    page_size: u32,
    /// Closing threshold for an open node, in encoded bytes.
    fill_limit: usize,
    /// A final node below this many bytes is rebalanced with its predecessor. This is half of
    /// `node_capacity`, which is the STO-10 acceptance floor (`underflow_threshold` is only a
    /// quarter of capacity, which would leave leaves between 25% and 50% full).
    min_fill: usize,
    levels: Vec<Level>,
}

impl Builder {
    fn new(page_size: u32) -> Builder {
        let cap = node_capacity(page_size);
        Builder {
            page_size,
            fill_limit: cap * BULK_FILL_PERCENT / 100,
            min_fill: cap / 2,
            levels: Vec::new(),
        }
    }

    /// Return the most recently pushed leaf key without cloning.
    fn last_leaf_key(&self) -> Option<&[u8]> {
        let lv = self.levels.first()?;
        lv.open
            .last()
            .or_else(|| lv.held.as_deref().and_then(|h| h.last()))
            .map(Item::key)
    }

    /// Add `item` to level `lvl`, closing the open node first when the item would overflow the
    /// fill target. A closed node is written one behind, when its successor closes.
    fn push(&mut self, sink: &mut dyn PageSink, lvl: usize, item: Item) -> Result<()> {
        while lvl >= self.levels.len() {
            self.levels.push(Level { open: Vec::new(), open_bytes: 0, held: None });
        }
        let kind = kind_of(lvl);
        let (has_open, open_bytes) = (!self.levels[lvl].open.is_empty(), self.levels[lvl].open_bytes);
        if has_open && open_bytes + cost(kind, false, &item) > self.fill_limit {
            let closed = std::mem::take(&mut self.levels[lvl].open);
            let older = self.levels[lvl].held.replace(closed);
            if let Some(items) = older {
                self.emit(sink, lvl, items)?;
            }
        }
        let lv = &mut self.levels[lvl];
        if lv.open.is_empty() {
            lv.open_bytes = header_len(kind);
        }
        lv.open_bytes += cost(kind, lv.open.is_empty(), &item);
        lv.open.push(item);
        Ok(())
    }

    /// Write a closed node of level `lvl` and register it with the parent level.
    fn emit(&mut self, sink: &mut dyn PageSink, lvl: usize, items: Vec<Item>) -> Result<()> {
        let first_key = match items.first() {
            Some(item) => item.key().to_vec(),
            None => return Err(PgError::internal("bulk build closed an empty node")),
        };
        let id = write_items(sink, lvl, items, self.page_size)?;
        self.push(sink, lvl + 1, Item::Child { key: first_key, id })
    }

    /// Close every level bottom-up and return the root. Levels that end up with a single node
    /// make that node the root.
    fn finish(&mut self, sink: &mut dyn PageSink) -> Result<PageId> {
        self.finish_from(sink, 0)
    }

    fn finish_from(&mut self, sink: &mut dyn PageSink, start_lvl: usize) -> Result<PageId> {
        if self.levels.len() <= start_lvl {
            return Ok(PageId::NONE);
        }
        let mut lvl = start_lvl;
        loop {
            let kind = kind_of(lvl);
            let is_top = self.levels.len() == lvl + 1;
            let held = self.levels[lvl].held.take();
            let open = std::mem::take(&mut self.levels[lvl].open);
            let open_bytes = self.levels[lvl].open_bytes;
            let Some(held) = held else {
                // Nothing was closed at this level, so it holds the only node and it is the root.
                if !is_top {
                    return Err(PgError::internal("bulk build level bookkeeping is inconsistent"));
                }
                return write_items(sink, lvl, open, self.page_size);
            };
            let (first, second) = if open_bytes < self.min_fill {
                let mut all = held;
                all.extend(open);
                rebalance(kind, all, self.page_size)?
            } else {
                (held, Some(open))
            };
            if second.is_none() && is_top {
                return write_items(sink, lvl, first, self.page_size);
            }
            self.emit(sink, lvl, first)?;
            if let Some(second) = second {
                self.emit(sink, lvl, second)?;
            }
            lvl += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::PageSource;
    use crate::btree::node::decode_node;
    use crate::btree::read::{get, RangeIter};
    use crate::format::consts::{payload_capacity, PageKind};
    use crate::format::page::{Page, PageRef};
    use pgarbor_common::{CommitSeq, SqlState};
    use std::collections::{BTreeMap, HashMap};
    use std::ops::Bound;
    use std::sync::Arc;

    /// Minimal in-memory sink: every allocated page is private.
    struct MemSink {
        page_size: u32,
        next: u64,
        pages: HashMap<u64, Arc<Page>>,
    }

    impl MemSink {
        fn new(page_size: u32) -> MemSink {
            MemSink { page_size, next: 1, pages: HashMap::new() }
        }
    }

    impl PageSource for MemSink {
        fn page_size(&self) -> u32 {
            self.page_size
        }
        fn read_page(&self, id: PageId) -> Result<PageRef> {
            match self.pages.get(&id.0) {
                Some(p) => Ok(Arc::clone(p)),
                None => Err(error::page_out_of_range(id, self.next - 1)),
            }
        }
    }

    impl PageSink for MemSink {
        fn alloc_page(&mut self) -> Result<PageId> {
            let id = self.next;
            self.next += 1;
            Ok(PageId(id))
        }
        fn write_page(&mut self, id: PageId, kind: PageKind, payload: Vec<u8>) -> Result<()> {
            if id.is_none() || id.0 >= self.next || payload.len() > payload_capacity(self.page_size) {
                return Err(PgError::internal("test sink rejected a write"));
            }
            self.pages.insert(id.0, Arc::new(Page { id, kind, commit_seq: CommitSeq(0), payload }));
            Ok(())
        }
        fn is_private(&self, id: PageId) -> bool {
            self.pages.contains_key(&id.0)
        }
        fn release_page(&mut self, id: PageId) -> Result<()> {
            self.pages.remove(&id.0);
            Ok(())
        }
    }

    fn items(n: usize, vlen: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        (0..n).map(|i| (format!("key{i:08}").into_bytes(), vec![(i % 251) as u8; vlen])).collect()
    }

    fn build(sink: &mut MemSink, data: &[(Vec<u8>, Vec<u8>)]) -> Result<PageId> {
        let mut it = data
            .iter()
            .map(|(k, v)| -> Result<(Vec<u8>, Vec<u8>)> { Ok((k.clone(), v.clone())) });
        build_from_sorted(sink, &mut it)
    }

    fn scan(sink: &MemSink, root: PageId) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        RangeIter::new(sink, root, Bound::Unbounded, Bound::Unbounded)?.collect()
    }

    fn root_level(sink: &MemSink, root: PageId) -> Result<u16> {
        let page = sink.read_page(root)?;
        match decode_node(&page)? {
            Node::Leaf(_) => Ok(0),
            Node::Internal(n) => Ok(n.level),
        }
    }

    /// Structural invariant walk: node levels, routing bounds, sorted keys, no empty or
    /// single-child internal nodes. Returns the encoded length of every leaf, in key order.
    fn check_node(
        sink: &MemSink,
        id: PageId,
        level: u16,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        leaf_lens: &mut Vec<usize>,
    ) -> Result<usize> {
        let page = sink.read_page(id)?;
        match decode_node(&page)? {
            Node::Leaf(leaf) => {
                if level != 0 {
                    return Err(PgError::internal(format!("leaf found at level {level}")));
                }
                let mut prev: Option<&[u8]> = None;
                for e in &leaf.entries {
                    let k = e.key.as_slice();
                    if prev.is_some_and(|p| k <= p)
                        || lo.is_some_and(|l| k < l)
                        || hi.is_some_and(|h| k >= h)
                    {
                        return Err(PgError::internal("leaf key violates ordering or routing bounds"));
                    }
                    prev = Some(k);
                }
                leaf_lens.push(leaf.encoded_len());
                Ok(leaf.entries.len())
            }
            Node::Internal(node) => {
                if level == 0 || node.level != level {
                    return Err(PgError::internal("internal node level mismatch"));
                }
                if node.entries.is_empty() {
                    return Err(PgError::internal("internal node without separators"));
                }
                let mut total = 0;
                for i in 0..node.num_children() {
                    let child_lo = if i == 0 { lo } else { Some(node.entries[i - 1].key.as_slice()) };
                    let child_hi = if i == node.entries.len() { hi } else { Some(node.entries[i].key.as_slice()) };
                    total += check_node(sink, node.child_at(i), level - 1, child_lo, child_hi, leaf_lens)?;
                }
                Ok(total)
            }
        }
    }

    fn check_tree(sink: &MemSink, root: PageId) -> Result<Vec<usize>> {
        let mut leaf_lens = Vec::new();
        if root.is_none() {
            return Ok(leaf_lens);
        }
        let level = root_level(sink, root)?;
        check_node(sink, root, level, None, None, &mut leaf_lens)?;
        Ok(leaf_lens)
    }

    fn assert_built(sink: &MemSink, root: PageId, expected: &[(Vec<u8>, Vec<u8>)]) {
        let got = scan(sink, root).expect("scan");
        assert_eq!(got.len(), expected.len());
        assert!(got == expected, "scan differs from input");
        let leaf_lens = check_tree(sink, root).expect("invariants");
        let cap = node_capacity(sink.page_size);
        if leaf_lens.len() > 1 {
            for len in &leaf_lens {
                assert!(len * 2 >= cap, "leaf {len} bytes is under half of capacity {cap}");
            }
        }
    }

    #[test]
    fn build_zero_items_gives_none() {
        let mut sink = MemSink::new(8192);
        let root = build(&mut sink, &[]).unwrap();
        assert!(root.is_none());
        assert!(scan(&sink, root).unwrap().is_empty());
    }

    #[test]
    fn build_one_item() {
        let mut sink = MemSink::new(8192);
        let data = items(1, 4);
        let root = build(&mut sink, &data).unwrap();
        assert_built(&sink, root, &data);
        assert_eq!(get(&sink, root, b"key00000000").unwrap(), Some(vec![0u8; 4]));
    }

    #[test]
    fn build_thousand_items() {
        for ps in [4096u32, 8192] {
            let mut sink = MemSink::new(ps);
            let data = items(1000, 16);
            let root = build(&mut sink, &data).unwrap();
            assert_built(&sink, root, &data);
            assert_eq!(get(&sink, root, b"key00000999").unwrap(), Some(vec![(999 % 251) as u8; 16]));
            assert!(get(&sink, root, b"key00001000").unwrap().is_none());
        }
    }

    #[test]
    fn build_hundred_thousand_items() {
        let mut sink = MemSink::new(8192);
        let data = items(100_000, 16);
        let root = build(&mut sink, &data).unwrap();
        assert!(root_level(&sink, root).unwrap() >= 1);
        assert_built(&sink, root, &data);
    }

    #[test]
    fn build_with_overflow_values() {
        let mut sink = MemSink::new(4096);
        let data: Vec<(Vec<u8>, Vec<u8>)> = (0..50usize)
            .map(|i| (format!("big{i:04}").into_bytes(), vec![(i % 7) as u8; 3000 + i * 13]))
            .collect();
        let root = build(&mut sink, &data).unwrap();
        assert_built(&sink, root, &data);
    }

    #[test]
    fn build_rejects_unsorted_keys() {
        let mut sink = MemSink::new(8192);
        let data = vec![(b"b".to_vec(), b"1".to_vec()), (b"a".to_vec(), b"2".to_vec())];
        let err = build(&mut sink, &data).unwrap_err();
        assert_eq!(err.message, "bulk build input keys are not strictly ascending");
        let dup = vec![(b"a".to_vec(), b"1".to_vec()), (b"a".to_vec(), b"2".to_vec())];
        assert!(build(&mut sink, &dup).is_err());
    }

    #[test]
    fn build_rejects_long_key() {
        let mut sink = MemSink::new(8192);
        let long = vec![b'x'; max_stored_key_len(8192) + 1];
        let err = build(&mut sink, &[(long, b"v".to_vec())]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    }

    #[test]
    fn apply_batch_fast_path_matches_model() {
        let mut sink = MemSink::new(8192);
        let mut batch = WriteBatch::new();
        let mut model = BTreeMap::new();
        for i in (0..3000usize).rev() {
            let k = format!("k{i:06}").into_bytes();
            let v = vec![(i % 200) as u8; 1 + i % 40];
            batch.put(&k, &v);
            model.insert(k, v);
        }
        let root = apply_batch(&mut sink, PageId::NONE, &batch).unwrap();
        let expected: Vec<_> = model.into_iter().collect();
        assert_eq!(scan(&sink, root).unwrap(), expected);
        check_tree(&sink, root).unwrap();
    }

    #[test]
    fn apply_batch_mixed_ops_match_model() {
        let mut sink = MemSink::new(4096);
        let base = items(2000, 8);
        let root = build(&mut sink, &base).unwrap();
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = base.iter().cloned().collect();
        let mut batch = WriteBatch::new();
        for i in (0..3000usize).step_by(3) {
            let k = format!("key{i:08}").into_bytes();
            batch.put(&k, b"replacement-value-0123456789");
            model.insert(k, b"replacement-value-0123456789".to_vec());
        }
        for i in (0..2000usize).step_by(7) {
            let k = format!("key{i:08}").into_bytes();
            batch.delete(&k);
            model.remove(&k);
        }
        let big = vec![9u8; 5000];
        batch.put(b"key00000005", &big);
        model.insert(b"key00000005".to_vec(), big.clone());
        let new_root = apply_batch(&mut sink, root, &batch).unwrap();
        let expected: Vec<_> = model.into_iter().collect();
        assert_eq!(scan(&sink, new_root).unwrap(), expected);
    }

    #[test]
    fn apply_batch_equals_one_by_one() {
        let mut sink = MemSink::new(4096);
        let base = items(500, 12);
        let root = build(&mut sink, &base).unwrap();
        let mut batch = WriteBatch::new();
        batch.delete(b"key00000010");
        batch.put(b"key00000011", b"changed");
        batch.put(b"zzz", b"tail");
        batch.delete(b"nonexistent");
        let batched = apply_batch(&mut sink, root, &batch).unwrap();
        let mut seq = root;
        for (k, v) in batch.iter() {
            seq = match v {
                Some(v) => put(&mut sink, seq, k, v).unwrap().root,
                None => crate::btree::delete::delete(&mut sink, seq, k).unwrap().root,
            };
        }
        assert_eq!(scan(&sink, batched).unwrap(), scan(&sink, seq).unwrap());
    }

    #[test]
    fn apply_batch_empty_batch_returns_root() {
        let mut sink = MemSink::new(8192);
        let root = build(&mut sink, &items(10, 2)).unwrap();
        assert_eq!(apply_batch(&mut sink, root, &WriteBatch::new()).unwrap(), root);
        assert!(apply_batch(&mut sink, PageId::NONE, &WriteBatch::new()).unwrap().is_none());
    }

    #[test]
    fn apply_batch_in_one_walk_matches_model() {
        // Long keys make deep trees with few keys to a node.
        for (ps, pad) in [(4096u32, 0usize), (8192, 0), (4096, 600), (4096, max_stored_key_len(4096) - 11)] {
            let mut sink = MemSink::new(ps);
            let mut model = std::collections::BTreeMap::new();
            let mut root = PageId::NONE;
            let mut seed = 7u64;
            let mut next = move |n: u64| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                (seed >> 33) % n
            };
            for round in 0..60 {
                let mut batch = WriteBatch::new();
                // Appends, scattered changes, and runs of deletes that empty whole pages.
                let from = next(20_000);
                for i in 0..next(1500) + 16 {
                    let n = match round % 3 {
                        0 => 20_000 + round * 2000 + i,
                        1 => next(20_000),
                        _ => from + i,
                    };
                    let mut key = format!("key{n:08}").into_bytes();
                    key.resize(key.len() + pad, b'x');
                    if round % 3 == 2 || next(4) == 0 {
                        batch.delete(&key);
                        model.remove(&key);
                    } else {
                        let len = if next(200) == 0 { 6000 } else { next(60) as usize };
                        let value = vec![(n % 251) as u8; len];
                        batch.put(&key, &value);
                        model.insert(key, value);
                    }
                }
                root = apply_batch(&mut sink, root, &batch).unwrap();
                check_tree(&sink, root).expect("invariants");
                let got = scan(&sink, root).unwrap();
                assert!(got.iter().map(|(k, v)| (k, v)).eq(model.iter()), "round {round}");
            }
            let mut batch = WriteBatch::new();
            for key in model.keys() {
                batch.delete(key);
            }
            assert!(apply_batch(&mut sink, root, &batch).unwrap().is_none());
        }
    }

    #[test]
    fn apply_batch_right_append_splice_matches_model() {
        for (ps, left_n, right_n) in [
            (4096u32, 300usize, 1000usize),
            (4096u32, 3000usize, 500usize),
            (4096u32, 3000usize, 5000usize),
            (8192u32, 5000usize, 10000usize),
        ] {
            let mut sink = MemSink::new(ps);
            let left_data: Vec<_> = (0..left_n)
                .map(|i| (format!("a{i:08}").into_bytes(), vec![(i % 251) as u8; 16]))
                .collect();
            let root = build(&mut sink, &left_data).unwrap();
            let mut batch = WriteBatch::new();
            let mut expected = left_data;
            for i in 0..right_n {
                let k = format!("b{i:08}").into_bytes();
                let v = vec![(i % 199) as u8; 16];
                batch.put(&k, &v);
                expected.push((k, v));
            }
            let merged = apply_batch(&mut sink, root, &batch).unwrap();
            check_tree(&sink, merged).unwrap();
            assert_eq!(scan(&sink, merged).unwrap(), expected);
        }
    }

    #[test]
    fn fixed_sorted_run_build_splice_and_count_range() {
        for (ps, n) in [(4096u32, 1usize), (4096, 50), (4096, 5000), (8192, 10_000)] {
            let mut bytes = Vec::with_capacity(n * 17);
            for i in 0..n as u32 {
                bytes.extend_from_slice(&16385u32.to_be_bytes());
                bytes.push(0x80);
                bytes.extend_from_slice(&(i ^ 0x8000_0000).to_be_bytes());
                bytes.extend_from_slice(&(i as u64 + 1).to_be_bytes());
            }
            let run = SortedRun::Fixed { key_len: 9, val_len: 8, bytes };
            let mut sink = MemSink::new(ps);
            let root = build_from_sorted_run(&mut sink, &run).unwrap();
            check_tree(&sink, root).unwrap();
            assert_eq!(count_range(&sink, root, &16385u32.to_be_bytes(), &16386u32.to_be_bytes()).unwrap(), n as u64);
            assert_eq!(count_range(&sink, root, &16384u32.to_be_bytes(), &16385u32.to_be_bytes()).unwrap(), 0);
            assert_eq!(count_range(&sink, root, &16386u32.to_be_bytes(), &16387u32.to_be_bytes()).unwrap(), 0);
            let got = scan(&sink, root).unwrap();
            assert_eq!(got.len(), n);
            assert_eq!(got[0].0.as_slice(), run.key_at(0));
            assert_eq!(got[n - 1].1.as_slice(), run.val_at(n - 1));

            // Right-edge splice with a second fixed run.
            let mut tail_bytes = Vec::with_capacity(400 * 17);
            for i in 0..400u32 {
                tail_bytes.extend_from_slice(&16386u32.to_be_bytes());
                tail_bytes.push(0x80);
                tail_bytes.extend_from_slice(&(i ^ 0x8000_0000).to_be_bytes());
                tail_bytes.extend_from_slice(&(i as u64 + 1).to_be_bytes());
            }
            let tail = SortedRun::Fixed { key_len: 9, val_len: 8, bytes: tail_bytes };
            let merged = apply_sorted_run(&mut sink, root, &tail).unwrap();
            check_tree(&sink, merged).unwrap();
            assert_eq!(count_range(&sink, merged, &16385u32.to_be_bytes(), &16386u32.to_be_bytes()).unwrap(), n as u64);
            assert_eq!(count_range(&sink, merged, &16386u32.to_be_bytes(), &16387u32.to_be_bytes()).unwrap(), 400);
            assert_eq!(count_range(&sink, merged, &16385u32.to_be_bytes(), &16387u32.to_be_bytes()).unwrap(), n as u64 + 400);
        }
    }

    #[test]
    fn for_each_range_and_packed_sorted_run() {
        let n = 5000usize;
        let mut key_offsets = Vec::with_capacity(n + 1);
        let mut val_offsets = Vec::with_capacity(n + 1);
        let mut keys = Vec::with_capacity(n * 12);
        let mut vals = Vec::with_capacity(n * 16);
        key_offsets.push(0);
        val_offsets.push(0);
        for i in 0..n as u64 {
            keys.extend_from_slice(&100u32.to_be_bytes());
            keys.extend_from_slice(&(i + 1).to_be_bytes());
            vals.extend_from_slice(format!("val-{i}").as_bytes());
            key_offsets.push(keys.len() as u32);
            val_offsets.push(vals.len() as u32);
        }
        let mut run = SortedRun::Packed { key_offsets, val_offsets, keys, vals };
        assert!(run.validate_strictly_ascending());
        let mut sink = MemSink::new(4096);
        let root = build_from_sorted_run(&mut sink, &run).unwrap();
        check_tree(&sink, root).unwrap();

        let mut seen = 0usize;
        let finished = for_each_range(
            &sink,
            root,
            &100u32.to_be_bytes(),
            &101u32.to_be_bytes(),
            &mut |k, v| {
                assert_eq!(k.len(), 12);
                let expected = format!("val-{seen}");
                assert_eq!(v, expected.as_bytes());
                seen += 1;
                Ok(true)
            },
        )
        .unwrap();
        assert!(finished);
        assert_eq!(seen, n);

        // Early stop returns Ok(false).
        let mut stopped = 0usize;
        let finished = for_each_range(
            &sink,
            root,
            &100u32.to_be_bytes(),
            &101u32.to_be_bytes(),
            &mut |_, _| {
                stopped += 1;
                Ok(stopped < 10)
            },
        )
        .unwrap();
        assert!(!finished);
        assert_eq!(stopped, 10);

        // retain_outside trims Packed run cleanly.
        let mut lo = Vec::new();
        lo.extend_from_slice(&100u32.to_be_bytes());
        lo.extend_from_slice(&10u64.to_be_bytes());
        let mut hi = Vec::new();
        hi.extend_from_slice(&100u32.to_be_bytes());
        hi.extend_from_slice(&20u64.to_be_bytes());
        let removed = run.retain_outside(&lo, &hi);
        assert!(removed > 0);
        assert_eq!(run.len(), n - 10);
        assert!(run.validate_strictly_ascending());
    }

    #[test]
    fn apply_sorted_run_single_leaf_middle_of_tree_and_invariants() {
        use crate::container::options::{CreateOptions, SyncMode};
        use crate::container::Container;
        use crate::io::MemVfs;
        use std::path::Path;
        use std::sync::Arc;

        let make_packed = |relid: u32, start: u64, count: usize, vtag: &str| {
            let mut key_offsets = Vec::with_capacity(count + 1);
            let mut val_offsets = Vec::with_capacity(count + 1);
            let mut keys = Vec::with_capacity(count * 12);
            let mut vals = Vec::with_capacity(count * 24);
            key_offsets.push(0);
            val_offsets.push(0);
            let r = relid.to_be_bytes();
            for i in start..start + count as u64 {
                keys.extend_from_slice(&r);
                keys.extend_from_slice(&i.to_be_bytes());
                vals.extend_from_slice(format!("{vtag}-{i}").as_bytes());
                key_offsets.push(keys.len() as u32);
                val_offsets.push(vals.len() as u32);
            }
            SortedRun::Packed { key_offsets, val_offsets, keys, vals }
        };

        for ps in [4096u32, 8192] {
            let mut sink = MemSink::new(ps);
            let mut model = BTreeMap::new();
            let mut base = Vec::new();
            // Keys strictly before relid 16385.
            for i in 0..300u64 {
                let mut k = 1259u32.to_be_bytes().to_vec();
                k.extend_from_slice(&i.to_be_bytes());
                let v = vec![(i % 251) as u8; 32];
                model.insert(k.clone(), v.clone());
                base.push((k, v));
            }
            // Existing row inside relid 16385 (tests interleaving & overwrite in same leaf).
            let mut k_exist = 16385u32.to_be_bytes().to_vec();
            k_exist.extend_from_slice(&5u64.to_be_bytes());
            model.insert(k_exist.clone(), b"old-5".to_vec());
            base.push((k_exist.clone(), b"old-5".to_vec()));
            // Untouched overflow cell after relid 16385 (forces middle-of-tree & preserves overflow).
            let ovf_key = b"s:ovf:big".to_vec();
            let ovf_val = vec![0xABu8; 5000];
            model.insert(ovf_key.clone(), ovf_val.clone());
            base.push((ovf_key.clone(), ovf_val));
            // Stats sentinel strictly after relid 16385.
            let stats_k = b"s:stats:stamp".to_vec();
            model.insert(stats_k.clone(), b"stamp-0".to_vec());
            base.push((stats_k.clone(), b"stamp-0".to_vec()));

            let root = build(&mut sink, &base).unwrap();
            let run = make_packed(16385, 1, 1500, "row");
            for i in 0..run.len() {
                let (k, v) = run.entry_at(i);
                model.insert(k.to_vec(), v.to_vec());
            }
            let merged = apply_sorted_run(&mut sink, root, &run).unwrap();
            check_tree(&sink, merged).unwrap();
            let expected: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(scan(&sink, merged).unwrap(), expected);

            // Second run appending within relid 16385 (still < stats_k) triggers parent internal split.
            let run2 = make_packed(16385, 1501, 2000, "more");
            for i in 0..run2.len() {
                let (k, v) = run2.entry_at(i);
                model.insert(k.to_vec(), v.to_vec());
            }
            let merged2 = apply_sorted_run(&mut sink, merged, &run2).unwrap();
            check_tree(&sink, merged2).unwrap();
            let expected2: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(scan(&sink, merged2).unwrap(), expected2);

            // Run touching the existing overflow key falls back cleanly without corrupting it.
            let mut ovf_run_k = Vec::new();
            ovf_run_k.extend_from_slice(&ovf_key);
            let mut ovf_k_off = vec![0u32];
            let mut ovf_v_off = vec![0u32];
            let mut ovf_vals = Vec::new();
            ovf_vals.extend_from_slice(b"replaced-ovf");
            ovf_k_off.push(ovf_run_k.len() as u32);
            ovf_v_off.push(ovf_vals.len() as u32);
            let ovf_run = SortedRun::Packed {
                key_offsets: ovf_k_off,
                val_offsets: ovf_v_off,
                keys: ovf_run_k,
                vals: ovf_vals,
            };
            let after_ovf = apply_sorted_run(&mut sink, merged2, &ovf_run).unwrap();
            check_tree(&sink, after_ovf).unwrap();
            assert_eq!(get(&sink, after_ovf, &ovf_key).unwrap().as_deref(), Some(&b"replaced-ovf"[..]));
        }

        // Verify CoW snapshot immutability on a real Container.
        let vfs = Arc::new(MemVfs::new());
        let c = Container::create_with(
            vfs,
            Path::new("/cow_bulk.pga"),
            &CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() },
        )
        .unwrap();
        let mut w = c.begin_write().unwrap();
        let mut init_batch = WriteBatch::new();
        init_batch.put(b"a:0", b"before");
        init_batch.put(b"s:stats", b"s0");
        let r0 = w.apply(PageId::NONE, &init_batch).unwrap();
        w.set_directory_root(r0);
        w.commit().unwrap();

        let snap0 = c.snapshot();
        let mut w = c.begin_write().unwrap();
        let mut b = WriteBatch::new();
        b.push_sorted_run(make_packed(16385, 1, 800, "cow"));
        let r1 = w.apply(r0, &b).unwrap();
        w.set_directory_root(r1);
        w.commit().unwrap();

        assert_eq!(get(&snap0, snap0.directory_root(), b"a:0").unwrap().as_deref(), Some(&b"before"[..]));
        assert_eq!(get(&snap0, snap0.directory_root(), b"s:stats").unwrap().as_deref(), Some(&b"s0"[..]));
        assert!(get(&snap0, snap0.directory_root(), &[16385u32.to_be_bytes().as_slice(), 1u64.to_be_bytes().as_slice()].concat()).unwrap().is_none());
        let snap1 = c.snapshot();
        assert_eq!(get(&snap1, snap1.directory_root(), &[16385u32.to_be_bytes().as_slice(), 800u64.to_be_bytes().as_slice()].concat()).unwrap().as_deref(), Some(&b"cow-800"[..]));

        // Non-ascending Packed run rejected cleanly.
        let bad = SortedRun::Packed {
            key_offsets: vec![0, 1, 2],
            val_offsets: vec![0, 1, 2],
            keys: b"ba".to_vec(),
            vals: b"12".to_vec(),
        };
        assert!(build_from_sorted_run(&mut MemSink::new(4096), &bad).is_err());
        let bad_off = SortedRun::Packed {
            key_offsets: vec![0, 2, 1],
            val_offsets: vec![0, 1, 2],
            keys: b"ab".to_vec(),
            vals: b"12".to_vec(),
        };
        assert!(build_from_sorted_run(&mut MemSink::new(4096), &bad_off).is_err());
        // Duplicate key rejected cleanly in single-leaf path.
        let dup = SortedRun::Packed {
            key_offsets: vec![0, 1, 2],
            val_offsets: vec![0, 1, 2],
            keys: b"mm".to_vec(),
            vals: b"12".to_vec(),
        };
        let mut s = MemSink::new(4096);
        let root = build(&mut s, &[(b"a".to_vec(), b"1".to_vec()), (b"z".to_vec(), b"9".to_vec())]).unwrap();
        assert!(try_apply_run_single_leaf(&mut s, root, &dup).is_err());
    }
}
