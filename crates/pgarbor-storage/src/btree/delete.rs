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

#[path = "delete_range.rs"]
mod delete_range;
use delete_range::{del_range_rec, rebalance, write_del_content, DelNodeCtx, KeyRange};
pub(crate) use delete_range::pick_split;

#[cfg(test)]
#[path = "delete_tests.rs"]
mod delete_tests;
