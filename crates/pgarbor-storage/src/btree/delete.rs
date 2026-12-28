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
        (Bound::Included(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b))
        | (Bound::Excluded(a), Bound::Excluded(b)) => a >= b,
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
    let Some(out) = del_range_rec(sink, root, Vec::new(), None, None, lower, upper, 0, &mut removed)? else {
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

/// Compact a validated leaf payload retaining only the indices in `kept`, zero `LeafEntry` clones.
fn compact_leaf_payload(payload: &[u8], spans: &[LeafSpan], kept: &[usize]) -> Result<Vec<u8>> {
    let nkeys = u16::try_from(kept.len())
        .map_err(|_| PgError::internal(format!("leaf node has {} entries", kept.len())))?;
    let slots_end = LEAF_HEADER_LEN + kept.len() * SLOT_LEN;
    let mut total = slots_end;
    for &i in kept {
        let s = &spans[i];
        let vbytes = if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        total += LEAF_CELL_OVERHEAD + s.key_len as usize + vbytes;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&nkeys.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.resize(slots_end, 0);
    for (slot_idx, &i) in kept.iter().enumerate() {
        let s = &spans[i];
        let cell_at = out.len();
        let off = u16::try_from(cell_at)
            .map_err(|_| PgError::internal(format!("leaf cell offset {cell_at} exceeds u16")))?;
        let slot = LEAF_HEADER_LEN + slot_idx * SLOT_LEN;
        out[slot..slot + SLOT_LEN].copy_from_slice(&off.to_le_bytes());
        let cell_start = s.key_start as usize - LEAF_CELL_OVERHEAD;
        let vbytes = if s.vtag == VTAG_OVERFLOW { OVERFLOW_REF_LEN } else { s.vlen as usize };
        let cell_end = s.val_start as usize + vbytes;
        out.extend_from_slice(&payload[cell_start..cell_end]);
    }
    debug_assert_eq!(out.len(), total);
    Ok(out)
}

fn release_span_overflow(sink: &mut dyn PageSink, payload: &[u8], span: &LeafSpan) -> Result<()> {
    if let LeafValueRef::Overflow { first, len } = span_value(payload, span) {
        release_overflow(sink, first, len)?;
    }
    Ok(())
}

/// Apply sorted delete keys to a single leaf using zero-copy span filtering.
fn del_leaf_batch(
    sink: &mut dyn PageSink,
    page: PageId,
    payload: &[u8],
    lower: Vec<u8>,
    keys: &[&[u8]],
    removed: &mut u64,
) -> Result<Option<DelOutcome>> {
    let spans = leaf_spans(page, payload)?;
    let n = spans.len();
    if n == 0 {
        return Ok(None);
    }
    let first_key = span_key(payload, &spans[0]);
    let last_key = span_key(payload, &spans[n - 1]);
    // Skip quickly if all keys fall strictly outside this leaf's span.
    if keys.last().is_some_and(|k| *k < first_key) || keys.first().is_some_and(|k| *k > last_key) {
        return Ok(None);
    }
    let mut kept = Vec::with_capacity(n);
    let mut gone_overflow: Vec<(PageId, u32)> = Vec::new();
    let mut deleted = 0u64;
    let mut j = keys.partition_point(|k| *k < first_key);
    for (i, span) in spans.iter().enumerate() {
        let entry_key = span_key(payload, span);
        while j < keys.len() && keys[j] < entry_key {
            j += 1;
        }
        if j < keys.len() && keys[j] == entry_key {
            deleted += 1;
            if let LeafValueRef::Overflow { first, len } = span_value(payload, span) {
                gone_overflow.push((first, len));
            }
            j += 1;
        } else {
            kept.push(i);
        }
    }
    if deleted == 0 {
        return Ok(None);
    }
    for (first, len) in gone_overflow {
        release_overflow(sink, first, len)?;
    }
    *removed += deleted;
    if kept.is_empty() {
        return Ok(Some(DelOutcome::Empty(vec![page])));
    }
    let new_payload = compact_leaf_payload(payload, &spans, &kept)?;
    if new_payload.len() >= underflow_threshold(sink.page_size()) {
        let nid = sink.cow_write(page, PageKind::Leaf, new_payload)?;
        return Ok(Some(DelOutcome::Written(nid)));
    }
    Ok(Some(DelOutcome::Small(DelContent {
        lower,
        cells: DelCells::RawLeaf(page, new_payload),
        old: vec![page],
    })))
}

/// Single-pass recursive delete for strictly ascending `keys`: every affected internal node and
/// leaf is read, rewritten, and rebalanced at most once.
fn del_batch_rec(
    sink: &mut dyn PageSink,
    page: PageId,
    lower: Vec<u8>,
    expect_level: Option<u16>,
    mut keys: &[&[u8]],
    depth: usize,
    removed: &mut u64,
) -> Result<Option<DelOutcome>> {
    if keys.is_empty() {
        return Ok(None);
    }
    if depth > MAX_DEPTH {
        return Err(error::invalid_page(page, "b-tree too deep, possible cycle"));
    }
    let pg = sink.read_page(page)?;
    if pg.kind != PageKind::Internal {
        if pg.kind != PageKind::Leaf {
            return Err(error::invalid_page(page, "expected a b-tree leaf"));
        }
        if expect_level.is_some_and(|e| e != 0) {
            return Err(error::invalid_page(page, format!("b-tree node has level 0, expected {:?}", expect_level)));
        }
        return del_leaf_batch(sink, page, &pg.payload, lower, keys, removed);
    }
    let view = InternalView::parse(pg.id, &pg.payload)?;
    let level = view.level();
    if expect_level.is_some_and(|e| e != level) {
        return Err(error::invalid_page(
            page,
            format!("b-tree node has level {level}, expected {:?}", expect_level),
        ));
    }
    let child_level = level
        .checked_sub(1)
        .ok_or_else(|| error::invalid_page(page, "internal node with level 0"))?;
    let count = view.num_children();
    let mut slots: Vec<DelSlot> = Vec::with_capacity(count);
    let mut changed = false;
    for i in 0..count {
        let child_id = view.child(i);
        let child_lower = if i == 0 { lower.clone() } else { view.key(i - 1).to_vec() };
        let here = if i + 1 < count {
            let sep = view.key(i);
            keys.partition_point(|k| *k < sep)
        } else {
            keys.len()
        };
        let (mine, rest) = keys.split_at(here);
        keys = rest;
        let out = if mine.is_empty() {
            None
        } else {
            del_batch_rec(sink, child_id, child_lower.clone(), Some(child_level), mine, depth + 1, removed)?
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
    finish_internal_slots(sink, page, level, lower, slots)
}

fn finish_internal_slots(
    sink: &mut dyn PageSink,
    page: PageId,
    level: u16,
    lower: Vec<u8>,
    mut slots: Vec<DelSlot>,
) -> Result<Option<DelOutcome>> {
    if slots.is_empty() {
        return Ok(Some(DelOutcome::Empty(vec![page])));
    }
    if slots.len() == 1 {
        let mut only = match slots.pop() {
            Some(DelSlot::Changed(c)) => c,
            Some(DelSlot::Kept(piece)) => open_del_piece(sink, piece)?,
            None => return Err(error::corrupt("b-tree node lost its children")),
        };
        only.old.push(page);
        only.lower = lower;
        return Ok(Some(DelOutcome::Small(only)));
    }
    let mut pieces = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            DelSlot::Kept(piece) => pieces.push(piece),
            DelSlot::Changed(content) => pieces.append(&mut write_del_content(sink, content)?),
        }
    }
    if pieces.len() == 1 {
        let mut only = open_del_piece(sink, pieces.remove(0))?;
        only.old.push(page);
        only.lower = lower;
        return Ok(Some(DelOutcome::Small(only)));
    }
    let content = DelContent { lower, cells: DelCells::Internal(level, pieces), old: vec![page] };
    if content.is_small(sink.page_size()) {
        return Ok(Some(DelOutcome::Small(content)));
    }
    let written = write_del_content(sink, content)?;
    if written.len() == 1 {
        return Ok(Some(DelOutcome::Written(written[0].1)));
    }
    let next_level = level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
    Ok(Some(DelOutcome::Small(DelContent {
        lower: Vec::new(),
        cells: DelCells::Internal(next_level, written),
        old: Vec::new(),
    })))
}

fn finalize_root(sink: &mut dyn PageSink, out: DelOutcome) -> Result<PageId> {
    let mut content = match out {
        DelOutcome::Empty(old) => {
            for p in old {
                sink.release_page(p)?;
            }
            return Ok(PageId::NONE);
        }
        DelOutcome::Written(id) => return Ok(id),
        DelOutcome::Small(c) => c,
    };
    for _ in 0..MAX_DEPTH {
        if let DelCells::Internal(_, children) = &content.cells
            && let [(_, child)] = children.as_slice()
        {
            let child = *child;
            for p in content.old {
                sink.release_page(p)?;
            }
            content = open_del_piece(sink, (Vec::new(), child))?;
            if let DelCells::Internal(_, children) = &content.cells
                && children.len() < 2
            {
                continue;
            }
            return Ok(child);
        }
        let level = content.level();
        let mut pieces = write_del_content(sink, content)?;
        if pieces.len() <= 1 {
            return Ok(pieces.pop().map_or(PageId::NONE, |p| p.1));
        }
        let next_level = level.checked_add(1).ok_or_else(|| error::corrupt("b-tree level overflow"))?;
        content = DelContent {
            lower: Vec::new(),
            cells: DelCells::Internal(next_level, pieces),
            old: Vec::new(),
        };
    }
    Err(error::corrupt("b-tree too deep, possible cycle"))
}

fn open_del_piece(sink: &mut dyn PageSink, (lower, page): Piece) -> Result<DelContent> {
    let pg = sink.read_page(page)?;
    let node = decode_node(&pg)?;
    let cells = match node {
        Node::Leaf(leaf) => DelCells::Leaf(leaf.entries),
        Node::Internal(n) => {
            let mut children = Vec::with_capacity(n.entries.len() + 1);
            children.push((Vec::new(), n.first_child));
            children.extend(n.entries.into_iter().map(|e| (e.key, e.child)));
            DelCells::Internal(n.level, children)
        }
    };
    Ok(DelContent { lower, cells, old: vec![page] })
}

fn decode_raw_leaf(content: &mut DelContent) -> Result<()> {
    if let DelCells::RawLeaf(id, payload) = &content.cells {
        let entries = LeafView::parse(*id, payload)?.to_owned_node().entries;
        content.cells = DelCells::Leaf(entries);
    }
    Ok(())
}

fn join_small_del(sink: &mut dyn PageSink, slots: &mut Vec<DelSlot>, level: u16) -> Result<()> {
    let ps = sink.page_size();
    let is_small = |slot: &DelSlot| match slot {
        DelSlot::Kept(_) => false,
        DelSlot::Changed(c) => c.level() < level || c.is_small(ps),
    };
    while let [.., a, b] = slots.as_slice()
        && (is_small(a) || is_small(b))
    {
        let (Some(b), Some(a)) = (slots.pop(), slots.pop()) else { break };
        let mut open_slot = |slot: DelSlot| match slot {
            DelSlot::Kept(piece) => open_del_piece(sink, piece),
            DelSlot::Changed(content) => Ok(content),
        };
        let (a, b) = (open_slot(a)?, open_slot(b)?);
        slots.push(DelSlot::Changed(join_del(sink, a, b)?));
    }
    Ok(())
}

fn join_del(sink: &mut dyn PageSink, mut a: DelContent, mut b: DelContent) -> Result<DelContent> {
    let missing = || error::corrupt("b-tree internal node without children");
    let (la, lb) = (a.level(), b.level());
    if la > lb {
        let DelCells::Internal(_, children) = &mut a.cells else { return Err(missing()) };
        let mut last = children.pop().ok_or_else(missing)?;
        if children.is_empty() {
            last.0.clone_from(&a.lower);
        }
        let below = open_del_piece(sink, last)?;
        let joined = join_del(sink, below, b)?;
        children.append(&mut write_del_content(sink, joined)?);
        return Ok(a);
    }
    if lb > la {
        let DelCells::Internal(_, children) = &mut b.cells else { return Err(missing()) };
        if children.is_empty() {
            return Err(missing());
        }
        let mut first = children.remove(0);
        first.0.clone_from(&b.lower);
        let below = open_del_piece(sink, first)?;
        let joined = join_del(sink, a, below)?;
        b.lower.clone_from(&joined.lower);
        let mut pieces = write_del_content(sink, joined)?;
        pieces.append(children);
        *children = pieces;
        return Ok(b);
    }
    decode_raw_leaf(&mut a)?;
    decode_raw_leaf(&mut b)?;
    match (&mut a.cells, b.cells) {
        (DelCells::Leaf(x), DelCells::Leaf(mut y)) => x.append(&mut y),
        (DelCells::Internal(_, x), DelCells::Internal(_, mut y)) => {
            if let Some(first) = y.first_mut() {
                first.0 = b.lower;
            }
            x.append(&mut y);
        }
        _ => return Err(missing()),
    }
    a.old.append(&mut b.old);
    Ok(a)
}

fn write_del_content(sink: &mut dyn PageSink, content: DelContent) -> Result<Vec<Piece>> {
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

/// Single-pass subtree-dropping recursive range delete.
#[allow(clippy::too_many_arguments)]
fn del_range_rec(
    sink: &mut dyn PageSink,
    page: PageId,
    lower_key: Vec<u8>,
    node_lo: Option<&[u8]>,
    node_hi: Option<&[u8]>,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    depth: usize,
    removed: &mut u64,
) -> Result<Option<DelOutcome>> {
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
            del_range_rec(sink, child_id, child_lower.clone(), clo, chi, lower, upper, depth + 1, removed)?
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
fn rebalance(sink: &mut dyn PageSink, parent: &mut InternalNode, i: usize, cp: PageId, cn: Node) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::insert::put;
    use crate::btree::node::{InternalView, LeafView};
    use crate::btree::read::{get, RangeIter};
    use crate::pager::PageSource;
    use crate::format::consts::PageKind;
    use crate::format::page::{Page, PageRef};
    use pgarbor_common::CommitSeq;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::Arc;

    const PS: u32 = 4096;

    struct MemSink {
        pages: HashMap<u64, (PageKind, Vec<u8>)>,
        private: HashSet<u64>,
        free: Vec<u64>,
        next: u64,
        writes: usize,
    }

    impl MemSink {
        fn new() -> MemSink {
            MemSink { pages: HashMap::new(), private: HashSet::new(), free: Vec::new(), next: 1, writes: 0 }
        }
        /// Simulate a commit: every page becomes shared.
        fn commit(&mut self) {
            self.private.clear();
            self.free.clear();
        }
    }

    impl PageSource for MemSink {
        fn page_size(&self) -> u32 {
            PS
        }
        fn read_page(&self, id: PageId) -> Result<PageRef> {
            match self.pages.get(&id.0) {
                Some((kind, payload)) => {
                    Ok(Arc::new(Page { id, kind: *kind, commit_seq: CommitSeq(1), payload: payload.clone() }))
                }
                None => Err(error::invalid_page(id, "no such page")),
            }
        }
    }

    impl PageSink for MemSink {
        fn alloc_page(&mut self) -> Result<PageId> {
            let id = match self.free.pop() {
                Some(id) => id,
                None => {
                    let id = self.next;
                    self.next += 1;
                    id
                }
            };
            self.private.insert(id);
            Ok(PageId(id))
        }
        fn write_page(&mut self, id: PageId, kind: PageKind, payload: Vec<u8>) -> Result<()> {
            if !self.private.contains(&id.0) {
                return Err(PgError::internal("write to shared page"));
            }
            self.writes += 1;
            self.pages.insert(id.0, (kind, payload));
            Ok(())
        }
        fn is_private(&self, id: PageId) -> bool {
            self.private.contains(&id.0)
        }
        fn release_page(&mut self, id: PageId) -> Result<()> {
            if self.private.remove(&id.0) {
                self.free.push(id.0);
            }
            Ok(())
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn make_key(n: u64, pad: usize) -> Vec<u8> {
        let mut k = format!("key-{n:08}").into_bytes();
        k.extend(std::iter::repeat_n(b'x', pad));
        k
    }

    /// Returns (depth, keys in order) after checking all invariants below `page`.
    fn check(
        sink: &MemSink,
        page: PageId,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        is_root: bool,
        out: &mut Vec<Vec<u8>>,
    ) -> u16 {
        let pg = sink.read_page(page).unwrap();
        match pg.kind {
            PageKind::Leaf => {
                let v = LeafView::parse(page, &pg.payload).unwrap();
                assert!(is_root || !v.is_empty(), "empty non-root leaf");
                for i in 0..v.len() {
                    let k = v.key(i);
                    if let Some(lo) = lo {
                        assert!(k >= lo, "key below lower bound");
                    }
                    if let Some(hi) = hi {
                        assert!(k < hi, "key above upper bound");
                    }
                    out.push(k.to_vec());
                }
                0
            }
            PageKind::Internal => {
                let v = InternalView::parse(page, &pg.payload).unwrap();
                assert!(!v.is_empty(), "internal node without separators");
                let mut level = None;
                for c in 0..v.num_children() {
                    let clo = if c == 0 { lo } else { Some(v.key(c - 1)) };
                    let chi = if c == v.len() { hi } else { Some(v.key(c)) };
                    let d = check(sink, v.child(c), clo, chi, false, out);
                    match level {
                        None => level = Some(d),
                        Some(l) => assert_eq!(l, d, "non-uniform depth"),
                    }
                }
                assert_eq!(level.unwrap() + 1, v.level());
                v.level()
            }
            k => panic!("unexpected page kind {k:?}"),
        }
    }

    fn verify(sink: &MemSink, root: PageId, model: &BTreeMap<Vec<u8>, Vec<u8>>) {
        if root.is_none() {
            assert!(model.is_empty());
            return;
        }
        let mut keys = Vec::new();
        check(sink, root, None, None, true, &mut keys);
        let expect: Vec<Vec<u8>> = model.keys().cloned().collect();
        assert_eq!(keys, expect);
        for (k, v) in model.iter().step_by(7) {
            assert_eq!(get(sink, root, k).unwrap().as_deref(), Some(v.as_slice()));
        }
    }

    #[test]
    fn deleting_sorted_keys_takes_each_leaf_once() {
        let mut s = MemSink::new();
        let mut root = PageId::NONE;
        let key = |i: u32| format!("k{i:06}").into_bytes();
        for i in 0..20_000u32 {
            let value = if i % 997 == 0 { vec![7u8; 20_000] } else { i.to_le_bytes().to_vec() };
            root = put(&mut s, root, &key(i), &value).unwrap().root;
        }
        s.commit();
        // Every other key, some absent ones, and one long run that empties whole leaves.
        let gone: Vec<Vec<u8>> = (0..25_000u32).filter(|i| i % 2 == 0 || (3_000..15_000).contains(i)).map(key).collect();
        let keys: Vec<&[u8]> = gone.iter().map(Vec::as_slice).collect();
        let (root, removed) = delete_sorted(&mut s, root, &keys).unwrap();
        let left: Vec<Vec<u8>> = (0..20_000u32).filter(|i| i % 2 == 1 && !(3_000..15_000).contains(i)).map(key).collect();
        assert_eq!(removed, 20_000 - left.len() as u64);
        let found: Vec<Vec<u8>> =
            RangeIter::new(&s, root, Bound::Unbounded, Bound::Unbounded).unwrap().map(|p| p.unwrap().0).collect();
        assert_eq!(found, left);
        let keys: Vec<&[u8]> = left.iter().map(Vec::as_slice).collect();
        assert_eq!(delete_sorted(&mut s, root, &keys).unwrap(), (PageId::NONE, left.len() as u64));
    }

    #[test]
    fn small_delete_and_absent() {
        let mut s = MemSink::new();
        let mut root = PageId::NONE;
        for k in [b"a", b"b", b"c"] {
            root = put(&mut s, root, k, b"v").unwrap().root;
        }
        s.commit();
        let w = s.writes;
        let r = delete(&mut s, root, b"zz").unwrap();
        assert!(!r.existed);
        assert_eq!(r.root, root);
        assert_eq!(s.writes, w, "absent key must not write");
        let r = delete(&mut s, root, b"b").unwrap();
        assert!(r.existed);
        assert_eq!(get(&s, r.root, b"b").unwrap(), None);
        assert_eq!(get(&s, r.root, b"a").unwrap().as_deref(), Some(&b"v"[..]));
        // The old root is untouched (copy-on-write).
        assert_eq!(get(&s, root, b"b").unwrap().as_deref(), Some(&b"v"[..]));
    }

    #[test]
    fn delete_from_empty_tree() {
        let mut s = MemSink::new();
        let r = delete(&mut s, PageId::NONE, b"a").unwrap();
        assert!(!r.existed);
        assert!(r.root.is_none());
    }

    #[test]
    fn random_interleavings_match_model() {
        for (seed, pad, shared) in [(1u64, 150usize, false), (7, 150, true), (99, 400, false), (12345, 30, true)] {
            // Deterministic seeds are listed in the table above; the multiply must wrap
            // (a plain `*` overflows u64 in debug builds for any seed >= 2).
            let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
            let mut s = MemSink::new();
            let mut root = PageId::NONE;
            let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            for step in 0..4000u32 {
                let n = rng.next() % 600;
                let k = make_key(n, pad + (n as usize % 3) * 20);
                // Phases: insert-heavy, then delete-heavy.
                let insert = if step < 1800 { rng.next() % 10 < 7 } else { rng.next() % 10 < 3 };
                if insert {
                    let vlen = if rng.next().is_multiple_of(40) { 3000 } else { (rng.next() % 50) as usize };
                    let v = vec![(n % 251) as u8; vlen];
                    root = put(&mut s, root, &k, &v).unwrap().root;
                    model.insert(k, v);
                } else {
                    let r = delete(&mut s, root, &k).unwrap();
                    assert_eq!(r.existed, model.remove(&k).is_some());
                    root = r.root;
                }
                if shared && step % 50 == 0 {
                    s.commit();
                }
                if step % 97 == 0 {
                    verify(&s, root, &model);
                }
            }
            verify(&s, root, &model);
            // Delete everything.
            let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
            for (j, k) in keys.iter().enumerate() {
                let r = delete(&mut s, root, k).unwrap();
                assert!(r.existed);
                root = r.root;
                model.remove(k);
                if j % 53 == 0 {
                    verify(&s, root, &model);
                }
            }
            assert!(root.is_none());
        }
    }

    #[test]
    fn delete_all_yields_none() {
        let mut s = MemSink::new();
        let mut root = PageId::NONE;
        for n in 0..500 {
            root = put(&mut s, root, &make_key(n, 100), b"value").unwrap().root;
        }
        for n in (0..500).rev() {
            let r = delete(&mut s, root, &make_key(n, 100)).unwrap();
            assert!(r.existed);
            root = r.root;
        }
        assert!(root.is_none());
    }

    #[test]
    fn range_delete_middle_prefix() {
        let mut s = MemSink::new();
        let mut root = PageId::NONE;
        let mut model = BTreeMap::new();
        for n in 0..3000u64 {
            let k = make_key(n, 10);
            root = put(&mut s, root, &k, b"v").unwrap().root;
            model.insert(k, b"v".to_vec());
        }
        let lo = make_key(500, 0);
        let hi = make_key(2500, 0);
        let r = delete_range(&mut s, root, Bound::Included(lo.as_slice()), Bound::Excluded(hi.as_slice())).unwrap();
        // Keys "key-00000500xxxxxxxxxx" >= lo; keys with n in 500..2500 are removed.
        assert_eq!(r.deleted, 2000);
        model.retain(|k, _| !(k.as_slice() >= lo.as_slice() && k.as_slice() < hi.as_slice()));
        verify(&s, r.root, &model);
        let all = delete_range(&mut s, r.root, Bound::Unbounded, Bound::Unbounded).unwrap();
        assert_eq!(all.deleted, 1000);
        assert!(all.root.is_none());
    }

    #[test]
    fn batched_delete_200k_rewrites_each_leaf_once() {
        let mut s = MemSink::new();
        let data: Vec<(Vec<u8>, Vec<u8>)> = (0..200_000u32)
            .map(|i| (i.to_be_bytes().to_vec(), i.to_le_bytes().to_vec()))
            .collect();
        let mut it = data.iter().map(|(k, v)| Ok((k.clone(), v.clone())));
        let root = crate::btree::bulk::build_from_sorted(&mut s, &mut it).unwrap();
        s.commit();
        // Delete 199,990 keys in unsorted order with duplicates; verify 10 survivors.
        let mut to_del: Vec<Vec<u8>> = (0..200_000u32)
            .filter(|i| i % 20_000 != 0)
            .map(|i| i.to_be_bytes().to_vec())
            .collect();
        to_del.reverse();
        let mut refs: Vec<&[u8]> = to_del.iter().map(Vec::as_slice).collect();
        let writes_before = s.writes;
        let (after, removed) = delete_batch(&mut s, root, &mut refs).unwrap();
        let writes_used = s.writes - writes_before;
        assert_eq!(removed, 199_990);
        assert!(writes_used < 60, "expected single-pass batched delete, used {writes_used} writes");
        let left: Vec<_> = RangeIter::new(&s, after, Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .map(|p| p.unwrap().0)
            .collect();
        let expected: Vec<_> = (0..200_000u32)
            .filter(|i| i % 20_000 == 0)
            .map(|i| i.to_be_bytes().to_vec())
            .collect();
        assert_eq!(left, expected);
    }
}
