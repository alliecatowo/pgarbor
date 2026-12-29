//! Point lookup and ordered range iteration (STORE-06). Lease STO-07.
//!
//! Reads never modify anything and work identically on snapshots, write txns and export sinks.
//! Key order is bytewise (`<[u8] as Ord>`), i.e. memcmp order with shorter-prefix-first.
use crate::btree::node::{
    internal_child_for_header, internal_header, internal_span_key, internal_spans, leaf_get_direct, leaf_spans,
    span_key, span_value, InternalSpan, LeafSpan, LeafValueRef, INTERNAL_CELL_OVERHEAD, INTERNAL_HEADER_LEN,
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
const MAX_DEPTH: usize = 64;

fn too_deep(id: PageId) -> PgError {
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
enum Loaded {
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
fn load_node(src: &dyn PageSource, id: PageId, expected: Option<u16>) -> Result<Loaded> {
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
fn child_index(page: &PageRef, spans: &[InternalSpan], key: &[u8]) -> usize {
    spans.partition_point(|s| internal_span_key(&page.payload, s) <= key)
}

fn child_of(first_child: PageId, spans: &[InternalSpan], i: usize) -> PageId {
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
fn descend(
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

fn beyond_upper(upper: &Bound<Vec<u8>>, key: &[u8]) -> bool {
    match upper {
        Bound::Unbounded => false,
        Bound::Included(u) => key > u.as_slice(),
        Bound::Excluded(u) => key >= u.as_slice(),
    }
}

// CONTRACT
/// Ascending iterator over `[lower, upper]` bounds. Lazy: holds one page per level (Arc'd), so
/// memory is O(height) regardless of range size. Yields owned `(key, value)`; overflow values are
/// read as they are reached. After the first `Err` the iterator is fused (returns `None`).
///
/// Semantics: `Included(k)` lower = first key >= k; `Excluded(k)` = first key > k; upper
/// analogous; `Unbounded` = open. An empty range (lower above upper) yields nothing — never panics
/// (unlike `BTreeMap::range`).
pub struct RangeIter<'a> {
    pub(crate) src: &'a dyn PageSource,
    pub(crate) stack: Vec<Frame>,
    pub(crate) upper: Bound<Vec<u8>>,
    pub(crate) done: bool,
}

impl<'a> RangeIter<'a> {
    /// Position at the first key satisfying `lower`: descend from `root` choosing at each internal
    /// node child `child_index(lower_key)` (Unbounded → child 0), pushing frames with
    /// `next_child = chosen + 1`; in the leaf set `next` to the binary-search position
    /// (`Included`: first >= k, `Excluded`: first > k). If `next` lands past the leaf's end,
    /// `advance` will pop up and continue. `root == NONE` → an iterator that is already done.
    /// Structural checks as in [`get`].
    pub fn new(src: &'a dyn PageSource, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<RangeIter<'a>> {
        let upper = match upper {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Included(u) => Bound::Included(u.to_vec()),
            Bound::Excluded(u) => Bound::Excluded(u.to_vec()),
        };
        let mut it = RangeIter { src, stack: Vec::new(), upper, done: false };
        if root.is_none() {
            it.done = true;
            return Ok(it);
        }
        let lower_key: Option<&[u8]> = match lower {
            Bound::Unbounded => None,
            Bound::Included(k) | Bound::Excluded(k) => Some(k),
        };
        let choose = |page: &PageRef, spans: &[InternalSpan]| match lower_key {
            None => 0,
            Some(k) => child_index(page, spans, k),
        };
        descend(src, &mut it.stack, root, None, &choose)?;
        if let (Some(k), Some(Frame::Leaf { page, spans, next })) = (lower_key, it.stack.last_mut()) {
            let pos = spans.binary_search_by(|s| span_key(&page.payload, s).cmp(k));
            let excluded = matches!(lower, Bound::Excluded(_));
            *next = match pos {
                Ok(i) if excluded => i + 1,
                Ok(i) | Err(i) => i,
            };
        }
        Ok(it)
    }

    /// Produce the next pair or `Ok(None)` at the end of range/tree. Algorithm: if top frame is a
    /// leaf with remaining entries, take entry `next`, stop (set done, return None) if its key is
    /// beyond `upper`, else materialize, increment, return. If the leaf is exhausted pop frames
    /// until an internal frame has `next_child <= len`, descend into that child down to its
    /// leftmost leaf (pushing frames, checking levels), and continue. Empty stack → None.
    pub fn advance(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.advance_loading(&|_| true)
    }

    /// [`RangeIter::advance`] that reads the value only of a key `load` wants; the others come with an
    /// empty value, and their overflow pages are not read.
    pub(crate) fn advance_loading(&mut self, load: &dyn Fn(&[u8]) -> bool) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if self.done {
            return Ok(None);
        }
        let src = self.src;
        loop {
            // Decide the next step while borrowing the top frame, then act after the borrow ends.
            let (child, child_level) = match self.stack.last_mut() {
                None => {
                    self.done = true;
                    return Ok(None);
                }
                Some(Frame::Leaf { page, spans, next }) => {
                    if *next < spans.len() {
                        let span = &spans[*next];
                        let key = span_key(&page.payload, span);
                        if beyond_upper(&self.upper, key) {
                            self.done = true;
                            return Ok(None);
                        }
                        let val = if load(key) { materialize(src, span_value(&page.payload, span)) } else { Ok(Vec::new()) };
                        let key = key.to_vec();
                        *next += 1;
                        return match val {
                            Ok(v) => Ok(Some((key, v))),
                            Err(e) => {
                                self.done = true;
                                Err(e)
                            }
                        };
                    }
                    self.stack.pop();
                    continue;
                }
                Some(Frame::Internal { level, first_child, spans, next_child, .. }) => {
                    if *next_child <= spans.len() {
                        let c = child_of(*first_child, spans, *next_child);
                        *next_child += 1;
                        (c, *level - 1)
                    } else {
                        self.stack.pop();
                        continue;
                    }
                }
            };
            if let Err(e) = descend(src, &mut self.stack, child, Some(child_level), &|_, _| 0) {
                self.done = true;
                return Err(e);
            }
        }
    }
}

impl Iterator for RangeIter<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.advance() {
            Ok(Some(kv)) => Some(Ok(kv)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// One level of [`RevIter`]'s root-to-leaf stack.
#[derive(Debug)]
enum RevFrame {
    /// Internal node: children not yet visited are `0..next_child` (walked right-to-left).
    Internal { level: u16, first_child: PageId, spans: Arc<Vec<InternalSpan>>, next_child: usize },
    /// Leaf: entries not yet yielded are `0..next` (walked right-to-left).
    Leaf { page: PageRef, spans: Arc<Vec<LeafSpan>>, next: usize },
}

/// Descend from `start` (expected level `expected`) to a leaf, pushing a frame per level. At each
/// internal node `choose` picks the child; the pushed frame keeps `next_child = chosen` so children
/// strictly to the left (`0..chosen`) remain to be visited. The leaf frame starts at `spans.len()`.
fn descend_rev(
    src: &dyn PageSource,
    stack: &mut Vec<RevFrame>,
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
                let next = spans.len();
                stack.push(RevFrame::Leaf { page, spans, next });
                return Ok(());
            }
            Loaded::Internal { page, level, first_child, spans } => {
                let idx = choose(&page, &spans);
                id = child_of(first_child, &spans, idx);
                expected = Some(level - 1);
                stack.push(RevFrame::Internal { level, first_child, spans, next_child: idx });
            }
        }
    }
}

fn below_lower(lower: &Bound<Vec<u8>>, key: &[u8]) -> bool {
    match lower {
        Bound::Unbounded => false,
        Bound::Included(l) => key < l.as_slice(),
        Bound::Excluded(l) => key <= l.as_slice(),
    }
}

/// Index of the rightmost child that can hold a key strictly less than `key`: number of
/// separators `< key`.
fn child_index_lt(page: &PageRef, spans: &[InternalSpan], key: &[u8]) -> usize {
    spans.partition_point(|s| internal_span_key(&page.payload, s) < key)
}

// CONTRACT
/// Descending iterator over `[lower, upper]` bounds. Lazy: holds one page per level (Arc'd), so
/// memory is O(height) and positioning is O(height) regardless of range size. Yields owned
/// `(key, value)`; overflow values are read only as they are reached. After the first `Err` the
/// iterator is fused (returns `None`).
///
/// Semantics: `Included(u)` upper = last key <= u; `Excluded(u)` = last key < u; lower analogous;
/// `Unbounded` = open. An empty range (lower above upper) yields nothing and never panics.
pub struct RevIter<'a> {
    pub(crate) src: &'a dyn PageSource,
    stack: Vec<RevFrame>,
    lower: Bound<Vec<u8>>,
    pub(crate) done: bool,
}

impl<'a> RevIter<'a> {
    /// Position at the last key satisfying `upper`: descend from `root` choosing at each internal
    /// node child `child_index(upper_key)` (`Included`), `child_index_lt(upper_key)` (`Excluded`),
    /// or `spans.len()` (`Unbounded`); in the leaf set `next` to the count of entries satisfying
    /// `upper`. `root == NONE` returns an iterator that is already done. Structural checks as in
    /// [`get`].
    pub fn new(src: &'a dyn PageSource, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<RevIter<'a>> {
        let lower = match lower {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Included(l) => Bound::Included(l.to_vec()),
            Bound::Excluded(l) => Bound::Excluded(l.to_vec()),
        };
        let mut it = RevIter { src, stack: Vec::new(), lower, done: false };
        if root.is_none() {
            it.done = true;
            return Ok(it);
        }
        let upper_key: Option<&[u8]> = match upper {
            Bound::Unbounded => None,
            Bound::Included(k) | Bound::Excluded(k) => Some(k),
        };
        let upper_excluded = matches!(upper, Bound::Excluded(_));
        let choose = |page: &PageRef, spans: &[InternalSpan]| match upper_key {
            None => spans.len(),
            Some(k) if upper_excluded => child_index_lt(page, spans, k),
            Some(k) => child_index(page, spans, k),
        };
        descend_rev(src, &mut it.stack, root, None, &choose)?;
        if let (Some(k), Some(RevFrame::Leaf { page, spans, next })) = (upper_key, it.stack.last_mut()) {
            let pos = spans.binary_search_by(|s| span_key(&page.payload, s).cmp(k));
            let included = !upper_excluded;
            *next = match pos {
                Ok(i) if included => i + 1,
                Ok(i) | Err(i) => i,
            };
        }
        Ok(it)
    }

    /// Produce the previous pair (in descending key order) or `Ok(None)` at the start of
    /// range/tree.
    pub fn advance(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.advance_loading(&|_| true)
    }

    /// [`RevIter::advance`] that reads the value only of a key `load` wants; the others come with
    /// an empty value, and their overflow pages are not read.
    pub(crate) fn advance_loading(&mut self, load: &dyn Fn(&[u8]) -> bool) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if self.done {
            return Ok(None);
        }
        let src = self.src;
        loop {
            let (child, child_level) = match self.stack.last_mut() {
                None => {
                    self.done = true;
                    return Ok(None);
                }
                Some(RevFrame::Leaf { page, spans, next }) => {
                    if *next > 0 {
                        let idx = *next - 1;
                        let span = &spans[idx];
                        let key = span_key(&page.payload, span);
                        if below_lower(&self.lower, key) {
                            self.done = true;
                            return Ok(None);
                        }
                        let val = if load(key) { materialize(src, span_value(&page.payload, span)) } else { Ok(Vec::new()) };
                        let key = key.to_vec();
                        *next = idx;
                        return match val {
                            Ok(v) => Ok(Some((key, v))),
                            Err(e) => {
                                self.done = true;
                                Err(e)
                            }
                        };
                    }
                    self.stack.pop();
                    continue;
                }
                Some(RevFrame::Internal { level, first_child, spans, next_child }) => {
                    if *next_child > 0 {
                        *next_child -= 1;
                        let c = child_of(*first_child, spans, *next_child);
                        (c, *level - 1)
                    } else {
                        self.stack.pop();
                        continue;
                    }
                }
            };
            if let Err(e) = descend_rev(src, &mut self.stack, child, Some(child_level), &|_, spans| spans.len()) {
                self.done = true;
                return Err(e);
            }
        }
    }
}

impl Iterator for RevIter<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.advance() {
            Ok(Some(kv)) => Some(Ok(kv)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::node::{InternalEntry, InternalNode, LeafEntry, LeafNode, LeafValue};
    use crate::btree::overflow::write_overflow;
    use crate::format::page::Page;
    use crate::pager::PageSink;
    use pgarbor_common::CommitSeq;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    const PS: u32 = 4096;

    #[derive(Default)]
    struct Store {
        pages: HashMap<u64, PageRef>,
        next: u64,
    }

    impl PageSource for Store {
        fn page_size(&self) -> u32 {
            PS
        }
        fn read_page(&self, id: PageId) -> Result<PageRef> {
            self.pages.get(&id.0).cloned().ok_or_else(|| error::invalid_page(id, "missing page"))
        }
    }

    impl PageSink for Store {
        fn alloc_page(&mut self) -> Result<PageId> {
            self.next += 1;
            Ok(PageId(self.next))
        }
        fn write_page(&mut self, id: PageId, kind: PageKind, payload: Vec<u8>) -> Result<()> {
            self.pages.insert(id.0, Arc::new(Page { id, kind, commit_seq: CommitSeq(1), payload }));
            Ok(())
        }
        fn is_private(&self, _id: PageId) -> bool {
            false
        }
        fn release_page(&mut self, id: PageId) -> Result<()> {
            self.pages.remove(&id.0);
            Ok(())
        }
    }

    fn inline(k: &str, v: &str) -> LeafEntry {
        LeafEntry { key: k.as_bytes().to_vec(), value: LeafValue::Inline(v.as_bytes().to_vec()) }
    }

    fn put_leaf(st: &mut Store, entries: Vec<LeafEntry>) -> PageId {
        let p = LeafNode { entries }.encode(PS).unwrap();
        st.write_new(PageKind::Leaf, p).unwrap()
    }

    fn put_internal(st: &mut Store, level: u16, first: PageId, rest: Vec<(&str, PageId)>) -> PageId {
        let n = InternalNode {
            level,
            first_child: first,
            entries: rest.into_iter().map(|(k, c)| InternalEntry { key: k.as_bytes().to_vec(), child: c }).collect(),
        };
        st.write_new(PageKind::Internal, n.encode(PS).unwrap()).unwrap()
    }

    type BuiltTree = (Store, PageId, BTreeMap<Vec<u8>, Vec<u8>>, Vec<u8>);

    /// Leaves {b,d} {f,h} {j,l}; "l" is an overflow value.
    fn build() -> BuiltTree {
        let mut st = Store::default();
        let big: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let first = write_overflow(&mut st, &big).unwrap();
        let l1 = put_leaf(&mut st, vec![inline("b", "1"), inline("d", "2")]);
        let l2 = put_leaf(&mut st, vec![inline("f", "3"), inline("h", "4")]);
        let l3 = put_leaf(
            &mut st,
            vec![inline("j", "5"), LeafEntry { key: b"l".to_vec(), value: LeafValue::Overflow { first, len: big.len() as u32 } }],
        );
        let root = put_internal(&mut st, 1, l1, vec![("f", l2), ("j", l3)]);
        let mut m = BTreeMap::new();
        for (k, v) in [("b", "1"), ("d", "2"), ("f", "3"), ("h", "4"), ("j", "5")] {
            m.insert(k.as_bytes().to_vec(), v.as_bytes().to_vec());
        }
        m.insert(b"l".to_vec(), big.clone());
        (st, root, m, big)
    }

    fn model(m: &BTreeMap<Vec<u8>, Vec<u8>>, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
        m.iter()
            .filter(|(k, _)| match lo {
                Bound::Unbounded => true,
                Bound::Included(l) => k.as_slice() >= l,
                Bound::Excluded(l) => k.as_slice() > l,
            })
            .filter(|(k, _)| match hi {
                Bound::Unbounded => true,
                Bound::Included(u) => k.as_slice() <= u,
                Bound::Excluded(u) => k.as_slice() < u,
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    #[test]
    fn get_hits_and_misses() {
        let (st, root, m, big) = build();
        for (k, v) in &m {
            assert_eq!(get(&st, root, k).unwrap().as_ref(), Some(v));
        }
        assert_eq!(get(&st, root, b"l").unwrap().unwrap(), big);
        let misses: [&[u8]; 8] = [b"a", b"c", b"e", b"g", b"i", b"k", b"m", b""];
        for k in misses {
            assert_eq!(get(&st, root, k).unwrap(), None);
        }
        assert_eq!(get(&st, PageId::NONE, b"b").unwrap(), None);
    }

    #[test]
    fn all_bound_combinations_match_model() {
        let (st, root, m, _) = build();
        let probes: [&[u8]; 14] = [b"", b"a", b"b", b"c", b"d", b"e", b"f", b"g", b"h", b"i", b"j", b"k", b"l", b"m"];
        let mut lows: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        let mut highs: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        for p in probes {
            lows.push(Bound::Included(p));
            lows.push(Bound::Excluded(p));
            highs.push(Bound::Included(p));
            highs.push(Bound::Excluded(p));
        }
        for lo in &lows {
            for hi in &highs {
                let got: Vec<_> = RangeIter::new(&st, root, *lo, *hi).unwrap().map(|r| r.unwrap()).collect();
                assert_eq!(got, model(&m, *lo, *hi), "lo={lo:?} hi={hi:?}");
            }
        }
    }

    #[test]
    fn empty_tree_and_single_leaf_root() {
        let st = Store::default();
        let mut it = RangeIter::new(&st, PageId::NONE, Bound::Unbounded, Bound::Unbounded).unwrap();
        assert!(it.next().is_none());
        let mut st = Store::default();
        let root = put_leaf(&mut st, vec![inline("a", "1"), inline("b", "2")]);
        let got: Vec<_> = RangeIter::new(&st, root, Bound::Excluded(&b"a"[..]), Bound::Unbounded)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(got, vec![(b"b".to_vec(), b"2".to_vec())]);
        assert_eq!(get(&st, root, b"a").unwrap(), Some(b"1".to_vec()));
    }

    #[test]
    fn wrong_child_level_is_rejected() {
        let mut st = Store::default();
        let l1 = put_leaf(&mut st, vec![inline("a", "1")]);
        let l2 = put_leaf(&mut st, vec![inline("m", "2")]);
        // Level 2 root whose children are leaves (should be level 1).
        let root = put_internal(&mut st, 2, l1, vec![("m", l2)]);
        assert!(get(&st, root, b"a").is_err());
        assert!(RangeIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).is_err());
        assert!(RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).is_err());
    }

    #[test]
    fn overflow_page_where_node_expected() {
        let mut st = Store::default();
        let first = write_overflow(&mut st, &vec![7u8; 10_000]).unwrap();
        assert!(get(&st, first, b"x").is_err());
        assert!(RevIter::new(&st, first, Bound::Unbounded, Bound::Unbounded).is_err());
    }

    #[test]
    fn rev_all_bound_combinations_match_model() {
        let (st, root, m, big) = build();
        let probes: [&[u8]; 14] = [b"", b"a", b"b", b"c", b"d", b"e", b"f", b"g", b"h", b"i", b"j", b"k", b"l", b"m"];
        let mut lows: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        let mut highs: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        for p in probes {
            lows.push(Bound::Included(p));
            lows.push(Bound::Excluded(p));
            highs.push(Bound::Included(p));
            highs.push(Bound::Excluded(p));
        }
        for lo in &lows {
            for hi in &highs {
                let mut expected = model(&m, *lo, *hi);
                expected.reverse();
                let got: Vec<_> = RevIter::new(&st, root, *lo, *hi).unwrap().map(|r| r.unwrap()).collect();
                assert_eq!(got, expected, "lo={lo:?} hi={hi:?}");
            }
        }
        let first = RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).unwrap().next().unwrap().unwrap();
        assert_eq!(first, (b"l".to_vec(), big));
    }

    #[test]
    fn rev_empty_tree_single_leaf_and_empty_leaf() {
        let st = Store::default();
        assert!(RevIter::new(&st, PageId::NONE, Bound::Unbounded, Bound::Unbounded).unwrap().next().is_none());

        let mut st = Store::default();
        let root = put_leaf(&mut st, vec![inline("a", "1"), inline("b", "2")]);
        let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Excluded(&b"b"[..]))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(got, vec![(b"a".to_vec(), b"1".to_vec())]);

        // Internal tree with an empty leaf and a separator whose key was deleted.
        let l1 = put_leaf(&mut st, vec![inline("a", "1"), inline("c", "2")]);
        let l2 = put_leaf(&mut st, vec![]);
        let l3 = put_leaf(&mut st, vec![inline("k", "3")]);
        let root = put_internal(&mut st, 1, l1, vec![("f", l2), ("j", l3)]);
        let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Included(&b"j"[..]))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(got, vec![(b"c".to_vec(), b"2".to_vec()), (b"a".to_vec(), b"1".to_vec())]);
        let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            got,
            vec![
                (b"k".to_vec(), b"3".to_vec()),
                (b"c".to_vec(), b"2".to_vec()),
                (b"a".to_vec(), b"1".to_vec()),
            ]
        );
    }

    #[test]
    fn rev_matches_fwd_across_splits_deletes_and_laziness() {
        use crate::btree::{delete, insert};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counted<'a>(&'a Store, AtomicUsize);
        impl PageSource for Counted<'_> {
            fn page_size(&self) -> u32 {
                self.0.page_size()
            }
            fn read_page(&self, id: PageId) -> Result<PageRef> {
                self.1.fetch_add(1, Ordering::Relaxed);
                self.0.read_page(id)
            }
        }

        let mut st = Store::default();
        let mut root = PageId::NONE;
        let mut m = BTreeMap::new();
        for i in 0u32..1500 {
            let k = format!("k{i:05}").into_bytes();
            let v = format!("v{i:05}-{}", "x".repeat(20)).into_bytes();
            root = insert::put(&mut st, root, &k, &v).unwrap().root;
            m.insert(k, v);
        }
        // Delete a third of the keys across leaves and internal boundaries.
        for i in (0u32..1500).step_by(3) {
            let k = format!("k{i:05}").into_bytes();
            root = delete::delete(&mut st, root, &k).unwrap().root;
            m.remove(&k);
        }

        // Lazy: reading the single highest key visits only one root-to-leaf path (far fewer than all pages).
        let counted = Counted(&st, AtomicUsize::new(0));
        let top = RevIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).unwrap().next().unwrap().unwrap();
        assert_eq!(top, m.iter().next_back().map(|(k, v)| (k.clone(), v.clone())).unwrap());
        let reads = counted.1.into_inner();
        assert!(reads <= 8, "expected O(height) page reads for top entry, got {reads}");

        // Full equality and bounded slices across splits.
        let mut expected: Vec<_> = m.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        expected.reverse();
        let got: Vec<_> = RevIter::new(&st, root, Bound::Unbounded, Bound::Unbounded).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(got, expected);

        let probes: Vec<Vec<u8>> = [0u32, 1, 150, 500, 999, 1499, 2000]
            .into_iter()
            .map(|i| format!("k{i:05}").into_bytes())
            .collect();
        for lo in &probes {
            for hi in &probes {
                for l in [Bound::Included(lo.as_slice()), Bound::Excluded(lo.as_slice())] {
                    for h in [Bound::Included(hi.as_slice()), Bound::Excluded(hi.as_slice())] {
                        let mut fwd: Vec<_> = RangeIter::new(&st, root, l, h).unwrap().map(|r| r.unwrap()).collect();
                        fwd.reverse();
                        let rev: Vec<_> = RevIter::new(&st, root, l, h).unwrap().map(|r| r.unwrap()).collect();
                        assert_eq!(rev, fwd, "lo={l:?} hi={h:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn rev_advance_loading_skips_overflow_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counted<'a>(&'a Store, AtomicUsize);
        impl PageSource for Counted<'_> {
            fn page_size(&self) -> u32 {
                self.0.page_size()
            }
            fn read_page(&self, id: PageId) -> Result<PageRef> {
                self.1.fetch_add(1, Ordering::Relaxed);
                self.0.read_page(id)
            }
        }

        let (st, root, _m, _big) = build();
        let counted = Counted(&st, AtomicUsize::new(0));
        let mut it = RevIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).unwrap();
        let (k, v) = it.advance_loading(&|key| key != b"l").unwrap().unwrap();
        assert_eq!((k, v), (b"l".to_vec(), Vec::new()));
        // Only root + rightmost leaf (2 pages), zero overflow pages.
        assert_eq!(counted.1.into_inner(), 2);
    }

    #[test]
    fn get_direct_enforces_depth_limit_and_corruption_checks() {
        // Cycle of internal pages: root points to itself at level 2 (Wait: level must decrement,
        // so build a chain of 66 internal nodes).
        let mut st = Store::default();
        let mut child = put_leaf(&mut st, vec![inline("a", "1")]);
        for lvl in 1..=65u16 {
            child = put_internal(&mut st, lvl, child, vec![("z", child)]);
        }
        let err = get(&st, child, b"a").unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::DATA_CORRUPTED);
        assert_eq!(err.detail.as_deref(), Some("b-tree too deep, possible cycle"));

        // Leaf found where internal level 1 expected.
        let mut st = Store::default();
        let leaf = put_leaf(&mut st, vec![inline("a", "1")]);
        let root = put_internal(&mut st, 2, leaf, vec![("m", leaf)]);
        let err = get(&st, root, b"a").unwrap_err();
        assert_eq!(err.detail.as_deref(), Some("expected level 1, found 0"));

        // Truncated internal node header.
        let bad = st.write_new(PageKind::Internal, vec![1, 0, 0]).unwrap();
        let err = get(&st, bad, b"a").unwrap_err();
        assert_eq!(err.detail.as_deref(), Some("truncated internal header"));

        // Corrupted leaf cell on the probed path with null overflow pointer.
        let mut bad_leaf = vec![1, 0, 0, 0, 6, 0, 1, 0, 1, 4, 0, 0, 0, b'k'];
        bad_leaf.extend_from_slice(&0u64.to_le_bytes());
        let bad_leaf_id = st.write_new(PageKind::Leaf, bad_leaf).unwrap();
        let err = get(&st, bad_leaf_id, b"k").unwrap_err();
        assert_eq!(err.detail.as_deref(), Some("cell 0 has null overflow pointer"));

        // Corrupted cell out of bounds on the probed path in an internal node.
        let mut bad_int = put_internal(&mut st, 1, leaf, vec![("m", leaf)]);
        let mut payload = st.read_page(bad_int).unwrap().payload.clone();
        payload[12..14].copy_from_slice(&2u16.to_le_bytes());
        bad_int = st.write_new(PageKind::Internal, payload).unwrap();
        let err = get(&st, bad_int, b"a").unwrap_err();
        assert_eq!(err.detail.as_deref(), Some("cell 0 out of bounds"));
    }

    #[test]
    fn get_direct_does_not_populate_parsed_cache() {
        let (st, root, m, _) = build();
        // Clear any slot collision entries for root, then confirm `get` leaves PARSED untouched
        // for freshly read pages while returning exact values.
        let slot = (root.0 % PARSED_SLOTS as u64) as usize;
        PARSED.with_borrow_mut(|c| c[slot] = None);
        for (k, v) in &m {
            assert_eq!(get(&st, root, k).unwrap().as_ref(), Some(v));
        }
        let cached = PARSED.with_borrow(|c| c[slot].is_some());
        assert!(!cached, "btree::read::get must bypass PARSED thread-local cache");
    }

    #[test]
    fn visit_range_all_bounds_overflow_and_early_stop() {
        let (st, root, m, big) = build();
        let probes: [&[u8]; 14] = [b"", b"a", b"b", b"c", b"d", b"e", b"f", b"g", b"h", b"i", b"j", b"k", b"l", b"m"];
        let mut lows: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        let mut highs: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        for p in probes {
            lows.push(Bound::Included(p));
            lows.push(Bound::Excluded(p));
            highs.push(Bound::Included(p));
            highs.push(Bound::Excluded(p));
        }
        for lo in &lows {
            for hi in &highs {
                let mut got = Vec::new();
                visit_range(&st, root, *lo, *hi, &mut |k, v| {
                    got.push((k.to_vec(), v.to_vec()));
                    Ok(true)
                })
                .unwrap();
                assert_eq!(got, model(&m, *lo, *hi), "lo={lo:?} hi={hi:?}");
            }
        }
        // Empty tree.
        let mut seen = 0usize;
        visit_range(&st, PageId::NONE, Bound::Unbounded, Bound::Unbounded, &mut |_, _| {
            seen += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(seen, 0);
        // Overflow value matches verbatim.
        let mut ovf = Vec::new();
        visit_range(&st, root, Bound::Included(&b"l"[..]), Bound::Included(&b"l"[..]), &mut |k, v| {
            ovf.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .unwrap();
        assert_eq!(ovf, vec![(b"l".to_vec(), big)]);
        // Early termination stops after 2 entries.
        let mut early = Vec::new();
        visit_range(&st, root, Bound::Unbounded, Bound::Unbounded, &mut |k, v| {
            early.push((k.to_vec(), v.to_vec()));
            Ok(early.len() < 2)
        })
        .unwrap();
        assert_eq!(early, vec![(b"b".to_vec(), b"1".to_vec()), (b"d".to_vec(), b"2".to_vec())]);
    }
}
