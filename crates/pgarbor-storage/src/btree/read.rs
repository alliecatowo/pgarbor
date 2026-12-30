//! Point lookup and ordered range iteration (STORE-06). Lease STO-07.
//!
//! Reads never modify anything and work identically on snapshots, write txns and export sinks.
//! Key order is bytewise (`<[u8] as Ord>`), i.e. memcmp order with shorter-prefix-first.

use crate::btree::node::{
    internal_child_for_header, internal_header, internal_span_key, internal_spans, leaf_get_direct, leaf_spans,
    InternalSpan, LeafSpan, LeafValueRef, INTERNAL_CELL_OVERHEAD, INTERNAL_HEADER_LEN,
    LEAF_CELL_OVERHEAD, LEAF_HEADER_LEN, OVERFLOW_REF_LEN, SLOT_LEN, VTAG_INLINE, VTAG_OVERFLOW,
};
use crate::btree::overflow::{chunk_capacity, pages_for, read_overflow, OVERFLOW_HEADER_LEN};
use crate::error;
use crate::format::consts::PageKind;
use crate::format::page::{Page, PageRef};
use crate::pager::PageSource;
use pgarbor_common::{PageId, PgError, Result};
use std::cell::RefCell;
use std::ops::Bound;
use std::sync::{Arc, Weak};

// CONTRACT
/// Materialize a leaf value (inline copy or overflow read).
pub fn materialize(src: &dyn PageSource, v: LeafValueRef<'_>) -> Result<Vec<u8>> {
    match v {
        LeafValueRef::Inline(b) => Ok(b.to_vec()),
        LeafValueRef::Overflow { first, len } => read_overflow(src, first, len),
    }
}

// CONTRACT
/// Point lookup. `root == NONE` → `Ok(None)`. Descend: at each internal page parse with
/// `internal_spans`, follow child `child_index(key)`; at the leaf binary-search with `leaf_spans`
/// and `materialize` the value. Structural checks during descent (XX001 via
/// `error::invalid_page`): a page of kind Overflow/FreeList where a node is expected; a child's
/// level must be exactly parent level - 1 (leaf = 0); depth > 64 ("b-tree too deep, possible
/// cycle").
///
/// Example: tree {a→1, b→2}: `get(src, root, b"b") == Ok(Some(b"2".to_vec()))`,
/// `get(src, root, b"c") == Ok(None)`.
pub fn get(src: &dyn PageSource, root: PageId, key: &[u8]) -> Result<Option<Vec<u8>>> {
    if root.is_none() {
        return Ok(None);
    }
    let mut id = root;
    let mut expected: Option<u16> = None;
    let mut depth = 0usize;
    loop {
        depth += 1;
        if depth > MAX_DEPTH {
            return Err(too_deep(id));
        }
        let page = src.read_page(id)?;
        match page.kind {
            PageKind::Leaf => {
                if let Some(x) = expected.filter(|x| *x != 0) {
                    return Err(error::invalid_page(id, format!("expected level {x}, found 0")));
                }
                return match leaf_get_direct(id, &page.payload, key)? {
                    Some(v) => Ok(Some(materialize(src, v)?)),
                    None => Ok(None),
                };
            }
            PageKind::Internal => {
                let (level, first_child, nkeys, slots_end) = internal_header(id, &page.payload)?;
                if let Some(x) = expected
                    && x != level
                {
                    return Err(error::invalid_page(id, format!("expected level {x}, found {level}")));
                }
                let route = internal_child_for_header(id, &page.payload, first_child, nkeys, slots_end, key)?;
                id = route.child;
                expected = Some(level - 1);
            }
            k => {
                return Err(error::invalid_page(id, format!("expected a b-tree node, found {} page", k.name())));
            }
        }
    }
}

/// Maximum root-to-leaf depth accepted before the tree is declared cyclic.
pub(super) const MAX_DEPTH: usize = 64;

pub(super) fn too_deep(id: PageId) -> PgError {
    error::invalid_page(id, "b-tree too deep, possible cycle")
}

fn bounds_are_empty(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> bool {
    match (lower, upper) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a > b
                || (a == b
                    && (matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_))))
        }
        _ => false,
    }
}

/// Read an overflow value chain directly into `out` (reusing its allocation across entries),
/// performing the exact validation of `overflow::read_overflow`.
fn read_overflow_into(src: &dyn PageSource, first: PageId, len: u32, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    let total = len as usize;
    if total == 0 {
        return Ok(());
    }
    let ps = src.page_size();
    let cap = chunk_capacity(ps);
    let n = pages_for(ps, len as u64) as usize;
    let pre = total.min(64 * 1024);
    if out.capacity() < pre {
        out.reserve(pre - out.capacity());
    }
    let mut cur = first;
    let mut prev = PageId::NONE;
    for k in 0..n {
        if cur.is_none() {
            return Err(error::invalid_page(prev, "overflow chain ends early"));
        }
        let page = src.read_page(cur)?;
        if page.kind != PageKind::Overflow {
            return Err(error::invalid_page(
                cur,
                format!("expected overflow page, found {} page", page.kind.name()),
            ));
        }
        let payload = page.payload.as_slice();
        if payload.len() < OVERFLOW_HEADER_LEN {
            return Err(error::invalid_page(
                cur,
                format!(
                    "overflow page payload has {} bytes, shorter than the {}-byte header",
                    payload.len(),
                    OVERFLOW_HEADER_LEN
                ),
            ));
        }
        let mut next_bytes = [0u8; OVERFLOW_HEADER_LEN];
        next_bytes.copy_from_slice(&payload[..OVERFLOW_HEADER_LEN]);
        let next = u64::from_le_bytes(next_bytes);
        let chunk = &payload[OVERFLOW_HEADER_LEN..];
        let expected = (total - k * cap).min(cap);
        if chunk.len() != expected {
            return Err(error::invalid_page(
                cur,
                format!("overflow chunk has {} bytes, expected {}", chunk.len(), expected),
            ));
        }
        let last = k + 1 == n;
        if last && next != 0 {
            return Err(error::invalid_page(cur, "overflow chain longer than value length"));
        }
        if !last && next == 0 {
            return Err(error::invalid_page(cur, "overflow chain ends early"));
        }
        out.extend_from_slice(chunk);
        prev = cur;
        cur = PageId(next);
    }
    Ok(())
}

#[inline]
fn leaf_key_at(payload: &[u8], id: PageId, nkeys: usize, idx: usize) -> Result<&[u8]> {
    if idx >= nkeys {
        return Err(error::invalid_page(id, "leaf slot index out of bounds"));
    }
    let slot = LEAF_HEADER_LEN + SLOT_LEN * idx;
    let slot_bytes = payload
        .get(slot..slot + SLOT_LEN)
        .ok_or_else(|| error::invalid_page(id, "truncated leaf slot array"))?;
    let cell_off = u16::from_le_bytes([slot_bytes[0], slot_bytes[1]]) as usize;
    let cell_hdr_end = cell_off
        .checked_add(LEAF_CELL_OVERHEAD)
        .ok_or_else(|| error::invalid_page(id, "leaf cell offset overflow"))?;
    let cell = payload
        .get(cell_off..cell_hdr_end)
        .ok_or_else(|| error::invalid_page(id, "truncated leaf cell header"))?;
    let klen = u16::from_le_bytes([cell[0], cell[1]]) as usize;
    let kend = cell_hdr_end
        .checked_add(klen)
        .ok_or_else(|| error::invalid_page(id, "leaf key length overflow"))?;
    payload.get(cell_hdr_end..kend).ok_or_else(|| error::invalid_page(id, "truncated leaf key"))
}

fn leaf_bound_pos(payload: &[u8], id: PageId, nkeys: usize, target: &[u8], strict: bool) -> Result<usize> {
    let mut lo = 0usize;
    let mut hi = nkeys;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let k = leaf_key_at(payload, id, nkeys, mid)?;
        let before = if strict { k <= target } else { k < target };
        if before {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

#[inline]
fn internal_cell_at(payload: &[u8], id: PageId, nkeys: usize, slots_end: usize, idx: usize) -> Result<(&[u8], PageId)> {
    if idx >= nkeys {
        return Err(error::invalid_page(id, "internal slot index out of bounds"));
    }
    let slot = INTERNAL_HEADER_LEN + SLOT_LEN * idx;
    let slot_bytes = payload
        .get(slot..slot + SLOT_LEN)
        .ok_or_else(|| error::invalid_page(id, "truncated internal slot array"))?;
    let cell_off = u16::from_le_bytes([slot_bytes[0], slot_bytes[1]]) as usize;
    if cell_off < slots_end {
        return Err(error::invalid_page(id, format!("cell {idx} out of bounds")));
    }
    let cell_hdr_end = cell_off
        .checked_add(INTERNAL_CELL_OVERHEAD)
        .ok_or_else(|| error::invalid_page(id, "internal cell offset overflow"))?;
    let cell = payload
        .get(cell_off..cell_hdr_end)
        .ok_or_else(|| error::invalid_page(id, format!("cell {idx} out of bounds")))?;
    let klen = u16::from_le_bytes([cell[0], cell[1]]) as usize;
    let child = PageId(u64::from_le_bytes([
        cell[2], cell[3], cell[4], cell[5], cell[6], cell[7], cell[8], cell[9],
    ]));
    if child.is_none() {
        return Err(error::invalid_page(id, format!("null child pointer at {}", idx + 1)));
    }
    let kend = cell_hdr_end
        .checked_add(klen)
        .ok_or_else(|| error::invalid_page(id, "internal key length overflow"))?;
    let key = payload
        .get(cell_hdr_end..kend)
        .ok_or_else(|| error::invalid_page(id, format!("cell {idx} out of bounds")))?;
    Ok((key, child))
}

fn internal_bound_pos(
    payload: &[u8],
    id: PageId,
    nkeys: usize,
    slots_end: usize,
    target: &[u8],
    strict: bool,
) -> Result<usize> {
    let mut lo = 0usize;
    let mut hi = nkeys;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (k, _) = internal_cell_at(payload, id, nkeys, slots_end, mid)?;
        let before = if strict { k < target } else { k <= target };
        if before {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// Zero-allocation ordered visitor over `[lower, upper]` directly from pinned leaf pages.
/// Inline keys and values are borrowed directly from the leaf page buffer; a single scratch
/// `Vec<u8>` is reused for overflow values. Callback returns `Ok(true)` to continue or
/// `Ok(false)` to stop early.
type RangeVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<bool>;
type ParsedSlot = Option<(Weak<Page>, Parsed)>;

pub fn visit_range(
    src: &dyn PageSource,
    root: PageId,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    f: RangeVisitor<'_>,
) -> Result<()> {
    if root.is_none() || bounds_are_empty(lower, upper) {
        return Ok(());
    }
    let mut overflow_buf = Vec::new();
    let all_inside = matches!((lower, upper), (Bound::Unbounded, Bound::Unbounded));
    let _ = visit_range_rec(src, root, None, all_inside, lower, upper, 0, &mut overflow_buf, f)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn visit_range_rec(
    src: &dyn PageSource,
    id: PageId,
    expected: Option<u16>,
    all_inside: bool,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    depth: usize,
    overflow_buf: &mut Vec<u8>,
    f: RangeVisitor<'_>,
) -> Result<bool> {
    if depth >= MAX_DEPTH {
        return Err(too_deep(id));
    }
    let page = src.read_page(id)?;
    match page.kind {
        PageKind::Leaf => {
            if let Some(x) = expected.filter(|x| *x != 0) {
                return Err(error::invalid_page(id, format!("expected level {x}, found 0")));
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
                let lo = match lower {
                    Bound::Unbounded => 0,
                    Bound::Included(k) => leaf_bound_pos(payload, id, nkeys, k, false)?,
                    Bound::Excluded(k) => leaf_bound_pos(payload, id, nkeys, k, true)?,
                };
                let hi = match upper {
                    Bound::Unbounded => nkeys,
                    Bound::Included(k) => leaf_bound_pos(payload, id, nkeys, k, true)?,
                    Bound::Excluded(k) => leaf_bound_pos(payload, id, nkeys, k, false)?,
                };
                (lo, hi)
            };
            let plen = payload.len();
            let slots = payload
                .get(LEAF_HEADER_LEN..slots_end)
                .ok_or_else(|| error::invalid_page(id, "truncated leaf slot array"))?;
            for idx in lo..hi {
                let sb = &slots[SLOT_LEN * idx..SLOT_LEN * idx + SLOT_LEN];
                let cell_off = u16::from_le_bytes([sb[0], sb[1]]) as usize;
                let cell_hdr_end = cell_off
                    .checked_add(LEAF_CELL_OVERHEAD)
                    .ok_or_else(|| error::invalid_page(id, "leaf cell offset overflow"))?;
                let hdr = payload
                    .get(cell_off..cell_hdr_end)
                    .ok_or_else(|| error::invalid_page(id, "truncated leaf cell header"))?;
                let klen = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let vtag = hdr[2];
                let vlen = u32::from_le_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]);
                let kstart = cell_hdr_end;
                let kend = kstart
                    .checked_add(klen)
                    .ok_or_else(|| error::invalid_page(id, "leaf key length overflow"))?;
                if vtag == VTAG_INLINE {
                    let vend = kend
                        .checked_add(vlen as usize)
                        .ok_or_else(|| error::invalid_page(id, "leaf value length overflow"))?;
                    if vend > plen {
                        if kend > plen {
                            return Err(error::invalid_page(id, "truncated leaf key"));
                        }
                        return Err(error::invalid_page(id, format!("cell {idx} out of bounds")));
                    }
                    if !f(&payload[kstart..kend], &payload[kend..vend])? {
                        return Ok(false);
                    }
                } else if vtag == VTAG_OVERFLOW {
                    let pend = kend
                        .checked_add(OVERFLOW_REF_LEN)
                        .ok_or_else(|| error::invalid_page(id, "leaf overflow pointer overflow"))?;
                    if pend > plen {
                        if kend > plen {
                            return Err(error::invalid_page(id, "truncated leaf key"));
                        }
                        return Err(error::invalid_page(id, format!("cell {idx} out of bounds")));
                    }
                    let pb = &payload[kend..pend];
                    let first = PageId(u64::from_le_bytes([pb[0], pb[1], pb[2], pb[3], pb[4], pb[5], pb[6], pb[7]]));
                    if first.is_none() {
                        return Err(error::invalid_page(id, format!("cell {idx} has null overflow pointer")));
                    }
                    read_overflow_into(src, first, vlen, overflow_buf)?;
                    if !f(&payload[kstart..kend], overflow_buf.as_slice())? {
                        return Ok(false);
                    }
                } else {
                    return Err(error::invalid_page(id, format!("invalid leaf value tag {vtag}")));
                }
            }
            Ok(true)
        }
        PageKind::Internal => {
            let payload = page.payload.as_slice();
            let (level, first_child, nkeys, slots_end) = internal_header(id, payload)?;
            if let Some(x) = expected
                && x != level
            {
                return Err(error::invalid_page(id, format!("expected level {x}, found {level}")));
            }
            let (lo_child, hi_child) = if all_inside {
                (0, nkeys)
            } else {
                let lo = match lower {
                    Bound::Unbounded => 0,
                    Bound::Included(k) | Bound::Excluded(k) => {
                        internal_bound_pos(payload, id, nkeys, slots_end, k, false)?
                    }
                };
                let hi = match upper {
                    Bound::Unbounded => nkeys,
                    Bound::Included(k) => internal_bound_pos(payload, id, nkeys, slots_end, k, false)?,
                    Bound::Excluded(k) => internal_bound_pos(payload, id, nkeys, slots_end, k, true)?,
                };
                (lo, hi)
            };
            if hi_child < lo_child {
                return Ok(true);
            }
            for i in lo_child..=hi_child {
                let child = if i == 0 {
                    first_child
                } else {
                    internal_cell_at(payload, id, nkeys, slots_end, i - 1)?.1
                };
                let lower_ok = all_inside || matches!(lower, Bound::Unbounded) || i > lo_child;
                let upper_ok = all_inside || matches!(upper, Bound::Unbounded) || i < hi_child;
                let child_inside = lower_ok && upper_ok;
                if !visit_range_rec(
                    src,
                    child,
                    Some(level - 1),
                    child_inside,
                    lower,
                    upper,
                    depth + 1,
                    overflow_buf,
                    f,
                )? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        k => Err(error::invalid_page(id, format!("expected a b-tree node, found {} page", k.name()))),
    }
}

/// A parsed b-tree node page.
pub(super) enum Loaded {
    Internal { page: PageRef, level: u16, first_child: PageId, spans: Arc<Vec<InternalSpan>> },
    Leaf { page: PageRef, spans: Arc<Vec<LeafSpan>> },
}

/// Parsed spans of recently used nodes. Parsing checks every cell, which dominates repeated
/// lookups into the same pages.
const PARSED_SLOTS: usize = 64;

#[derive(Clone)]
enum Parsed {
    Internal(u16, PageId, Arc<Vec<InternalSpan>>),
    Leaf(Arc<Vec<LeafSpan>>),
}

thread_local! {
    static PARSED: RefCell<[ParsedSlot; PARSED_SLOTS]> =
        const { RefCell::new([const { None }; PARSED_SLOTS]) };
}

/// Parse a node page, or reuse the result for this very page image: pages behind a `PageRef` never
/// change, and the held `Weak` keeps the address from being reused.
fn parse_node(page: &PageRef, id: PageId) -> Result<Parsed> {
    let slot = (id.0 % PARSED_SLOTS as u64) as usize;
    let hit = PARSED.with_borrow(|c| match &c[slot] {
        Some((weak, parsed)) if weak.as_ptr() == Arc::as_ptr(page) => Some(parsed.clone()),
        _ => None,
    });
    if let Some(parsed) = hit {
        return Ok(parsed);
    }
    let parsed = if page.kind == PageKind::Leaf {
        Parsed::Leaf(Arc::new(leaf_spans(id, &page.payload)?))
    } else {
        let (level, first_child, spans) = internal_spans(id, &page.payload)?;
        Parsed::Internal(level, first_child, Arc::new(spans))
    };
    PARSED.with_borrow_mut(|c| c[slot] = Some((Arc::downgrade(page), parsed.clone())));
    Ok(parsed)
}

/// Read and parse page `id`, checking its kind and (when `expected` is given) its level.
pub(super) fn load_node(src: &dyn PageSource, id: PageId, expected: Option<u16>) -> Result<Loaded> {
    let page = src.read_page(id)?;
    if !matches!(page.kind, PageKind::Leaf | PageKind::Internal) {
        return Err(error::invalid_page(id, format!("expected a b-tree node, found {} page", page.kind.name())));
    }
    if page.kind == PageKind::Leaf
        && let Some(x) = expected.filter(|x| *x != 0) {
            return Err(error::invalid_page(id, format!("expected level {x}, found 0")));
        }
    match parse_node(&page, id)? {
        Parsed::Leaf(spans) => Ok(Loaded::Leaf { page, spans }),
        Parsed::Internal(level, first_child, spans) => {
            if level == 0 {
                return Err(error::invalid_page(id, "internal page has level 0"));
            }
            if let Some(x) = expected
                && x != level {
                    return Err(error::invalid_page(id, format!("expected level {x}, found {level}")));
                }
            Ok(Loaded::Internal { page, level, first_child, spans })
        }
    }
}

/// Index of the child covering `key`: number of separators `<= key`.
pub(super) fn child_index(page: &PageRef, spans: &[InternalSpan], key: &[u8]) -> usize {
    spans.partition_point(|s| internal_span_key(&page.payload, s) <= key)
}

pub(super) fn child_of(first_child: PageId, spans: &[InternalSpan], i: usize) -> PageId {
    if i == 0 {
        first_child
    } else {
        spans[i - 1].child
    }
}

/// One level of the iterator's root-to-leaf stack.
#[derive(Debug)]
pub(crate) enum Frame {
    /// Internal node: children not yet visited are `next_child..=spans.len()`.
    Internal { level: u16, first_child: PageId, spans: Arc<Vec<InternalSpan>>, next_child: usize },
    /// Leaf: entries not yet yielded are `next..spans.len()`.
    Leaf { page: PageRef, spans: Arc<Vec<LeafSpan>>, next: usize },
}

/// Descend from `start` (expected level `expected`) to a leaf, pushing a frame per level. At each
/// internal node `choose` picks the child; the pushed frame has `next_child = chosen + 1`. The
/// leaf frame is pushed with `next = 0`.
pub(super) fn descend(
    src: &dyn PageSource,
    stack: &mut Vec<Frame>,
    start: PageId,
    mut expected: Option<u16>,
    choose: &dyn Fn(&PageRef, &[InternalSpan]) -> usize,
) -> Result<()> {
    let mut id = start;
    loop {
        if stack.len() >= MAX_DEPTH {
            return Err(too_deep(id));
        }
        match load_node(src, id, expected)? {
            Loaded::Leaf { page, spans } => {
                stack.push(Frame::Leaf { page, spans, next: 0 });
                return Ok(());
            }
            Loaded::Internal { page, level, first_child, spans } => {
                let idx = choose(&page, &spans);
                id = child_of(first_child, &spans, idx);
                expected = Some(level - 1);
                stack.push(Frame::Internal { level, first_child, spans, next_child: idx + 1 });
            }
        }
    }
}

pub(super) fn beyond_upper(upper: &Bound<Vec<u8>>, key: &[u8]) -> bool {
    match upper {
        Bound::Unbounded => false,
        Bound::Included(u) => key > u.as_slice(),
        Bound::Excluded(u) => key >= u.as_slice(),
    }
}

#[path = "read_iter.rs"]
mod read_iter;

pub use read_iter::{RangeIter, RevIter};

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
