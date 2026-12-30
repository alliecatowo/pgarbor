//! Fast staged zero-decode path for `apply_sorted`.

use super::*;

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
    let Some(mut content) = apply_node(sink, page_ref_root(root, None, true, 0), ops, &mut scratch)? else {
        return Ok(root);
    };
    if let Cells::Ready(pieces) = content.cells {
        return write_internal_pieces_bottom_up(sink, pieces, 1, content.append);
    }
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
pub(super) fn try_apply_fast(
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
                    StagedInternalNode {
                        page,
                        payload: &page_ref.payload,
                        level,
                        nkeys,
                        slots_end,
                        route,
                    },
                    ops,
                    StagedPos { rightmost, depth },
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
                StagedInternalNode {
                    page,
                    payload: &page_ref.payload,
                    level,
                    nkeys,
                    slots_end,
                    route,
                },
                ops,
                StagedPos { rightmost, depth },
                scratch,
            )
        }
        _ => Ok(StagedOutcome::Fallback),
    }
}

struct StagedInternalNode<'a> {
    page: PageId,
    payload: &'a [u8],
    level: u16,
    nkeys: usize,
    slots_end: usize,
    route: crate::btree::node::InternalRoute,
}

#[derive(Clone, Copy)]
struct StagedPos {
    rightmost: bool,
    depth: usize,
}

fn try_apply_staged_internal(
    src: &dyn crate::pager::PageSource,
    node: StagedInternalNode<'_>,
    mut rest: &[Op],
    pos: StagedPos,
    scratch: &mut ApplyScratch,
) -> Result<StagedOutcome> {
    let StagedInternalNode { page, payload, level, nkeys, slots_end, mut route } = node;
    let StagedPos { rightmost, depth } = pos;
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
        route = internal_child_from(
            InternalNodeSlice { id: page, payload, nkeys, slots_end },
            InternalSearchStart { start_idx, child: lo_child, child_off: lo_off, lo_key: Some(lo_sep) },
            rest[0].0,
        )?;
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

