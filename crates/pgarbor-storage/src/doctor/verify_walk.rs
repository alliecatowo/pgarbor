//! Explicit DFS B-tree walker used by `doctor::verify`.
use super::{corrupt_issue, in_bounds, is_corruption, TreeStats};
use crate::btree::long_key::max_stored_key_len;
use crate::btree::node::{
    internal_span_key, internal_spans, leaf_spans, max_inline_value, node_capacity, span_key,
    span_value, LeafValueRef,
};
use crate::btree::overflow::chain_pages;
use crate::doctor::report::Issue;
use crate::format::consts::PageKind;
use crate::format::page::PageRef;
use crate::gc::trace::ReachSet;
use crate::pager::PageSource;
use pgarbor_common::{PageId, PgError, Result};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub(super) struct NodeMeta {
    level: u16,
    min_key: Option<Vec<u8>>,
    max_key: Option<Vec<u8>>,
}

pub(super) fn verify_tree_inner(
    src: &dyn PageSource,
    root: PageId,
    label: &str,
    seen_global: &mut ReachSet,
    seen_meta: &mut HashMap<PageId, NodeMeta>,
    issues: &mut Vec<Issue>,
) -> Result<TreeStats> {
    if root.is_none() {
        return Ok(TreeStats::default());
    }
    let ps = src.page_size();
    let mut tc = TreeCheck {
        src,
        label,
        seen_in_tree: HashSet::new(),
        stats: TreeStats::default(),
        max_key: max_stored_key_len(ps),
        cap: node_capacity(ps),
        max_inline: max_inline_value(ps),
    };
    let mut stack = vec![Frame { id: root, expect_level: None, lo: None, hi: None, is_root: true }];
    while let Some(frame) = stack.pop() {
        let children = tc.check_frame(&frame, seen_global, seen_meta, issues)?;
        stack.extend(children.into_iter().rev());
    }
    Ok(tc.stats)
}

/// One pending page of the explicit DFS stack, with the key range inherited from its parent.
struct Frame {
    id: PageId,
    /// Level the page must have (children of a level-L node have level L-1); None for the root.
    expect_level: Option<u16>,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
    is_root: bool,
}

struct TreeCheck<'a> {
    src: &'a dyn PageSource,
    label: &'a str,
    seen_in_tree: HashSet<PageId>,
    stats: TreeStats,
    max_key: usize,
    cap: usize,
    max_inline: usize,
}

impl<'a> TreeCheck<'a> {
    /// Corruption becomes an Error issue on `page`; anything else aborts.
    fn fail(&self, e: PgError, page: PageId, issues: &mut Vec<Issue>) -> Result<Vec<Frame>> {
        if is_corruption(&e) {
            issues.push(corrupt_issue(&e, Some(page), Some(self.label)));
            Ok(Vec::new())
        } else {
            Err(e)
        }
    }

    fn validate_cached_node(&self, f: &Frame, meta: &NodeMeta, issues: &mut Vec<Issue>) {
        if let Some(want) = f.expect_level && meta.level != want {
            issues.push(Issue::error(Some(f.id), Some(self.label), format!("shared page {} has level {} where level {want} was expected (non-uniform depth)", f.id.0, meta.level)));
        }
        if let Some(min_k) = meta.min_key.as_deref() && !in_bounds(min_k, f.lo.as_deref(), f.hi.as_deref()) {
            issues.push(Issue::error(Some(f.id), Some(self.label), format!("shared page {} minimum key lies outside the key range of its parent separators", f.id.0)));
        }
        if let Some(max_k) = meta.max_key.as_deref() && !in_bounds(max_k, f.lo.as_deref(), f.hi.as_deref()) {
            issues.push(Issue::error(Some(f.id), Some(self.label), format!("shared page {} maximum key lies outside the key range of its parent separators", f.id.0)));
        }
    }

    /// Check one page; returns the children to visit, in ascending key order.
    fn check_frame(
        &mut self,
        f: &Frame,
        seen_global: &mut ReachSet,
        seen_meta: &mut HashMap<PageId, NodeMeta>,
        issues: &mut Vec<Issue>,
    ) -> Result<Vec<Frame>> {
        let id = f.id;
        if !self.seen_in_tree.insert(id) {
            issues.push(Issue::error(Some(id), Some(self.label), format!("page {} referenced twice (cycle or shared subtree inside one tree)", id.0)));
            return Ok(Vec::new());
        }
        if seen_global.contains(id) {
            // Already verified through another tree of this snapshot: still validate kind, level,
            // and key bounds against this parent frame.
            if let Some(meta) = seen_meta.get(&id) {
                self.validate_cached_node(f, meta, issues);
            } else {
                let page = match self.src.read_page(id) {
                    Ok(p) => p,
                    Err(e) => return self.fail(e, id, issues),
                };
                let meta = match page.kind {
                    PageKind::Leaf => leaf_spans(id, &page.payload).ok().map(|spans| NodeMeta {
                        level: 0,
                        min_key: spans.first().map(|s| span_key(&page.payload, s).to_vec()),
                        max_key: spans.last().map(|s| span_key(&page.payload, s).to_vec()),
                    }),
                    PageKind::Internal => internal_spans(id, &page.payload).ok().map(|(lvl, _, spans)| NodeMeta {
                        level: lvl,
                        min_key: spans.first().map(|s| internal_span_key(&page.payload, s).to_vec()),
                        max_key: spans.last().map(|s| internal_span_key(&page.payload, s).to_vec()),
                    }),
                    other => {
                        issues.push(Issue::error(Some(id), Some(self.label), format!("expected a leaf or internal node page, found {} page", other.name())));
                        None
                    }
                };
                if let Some(m) = meta {
                    self.validate_cached_node(f, &m, issues);
                    seen_meta.insert(id, m);
                }
            }
            return Ok(Vec::new());
        }
        seen_global.insert(id);
        let page = match self.src.read_page(id) {
            Ok(p) => p,
            Err(e) => return self.fail(e, id, issues),
        };
        self.stats.pages += 1;
        match page.kind {
            PageKind::Leaf => self.check_leaf(f, &page, seen_global, seen_meta, issues),
            PageKind::Internal => self.check_internal(f, &page, seen_meta, issues),
            other => {
                issues.push(Issue::error(Some(id), Some(self.label), format!("expected a leaf or internal node page, found {} page", other.name())));
                Ok(Vec::new())
            }
        }
    }

    fn check_leaf(
        &mut self,
        f: &Frame,
        page: &PageRef,
        seen_global: &mut ReachSet,
        seen_meta: &mut HashMap<PageId, NodeMeta>,
        issues: &mut Vec<Issue>,
    ) -> Result<Vec<Frame>> {
        let id = f.id;
        if let Some(want) = f.expect_level && want != 0 {
            issues.push(Issue::error(Some(id), Some(self.label), format!("leaf page found where a level {want} node was expected (non-uniform depth)")));
            return Ok(Vec::new());
        }
        let spans = match leaf_spans(id, &page.payload) {
            Ok(s) => s,
            Err(e) => return self.fail(e, id, issues),
        };
        self.stats.leaves += 1;
        self.stats.entries += spans.len() as u64;
        if f.is_root { self.stats.height = 1; }
        if page.payload.len() > self.cap {
            issues.push(Issue::error(Some(id), Some(self.label), format!("leaf of {} bytes exceeds node capacity {}", page.payload.len(), self.cap)));
        }
        if spans.is_empty() {
            let msg = if f.is_root {
                "root leaf has no entries (empty tree should use the null root)"
            } else {
                "non-root leaf has no entries"
            };
            issues.push(Issue::warning(Some(id), Some(self.label), msg));
        }
        let payload: &[u8] = &page.payload;
        seen_meta.insert(
            id,
            NodeMeta {
                level: 0,
                min_key: spans.first().map(|s| span_key(payload, s).to_vec()),
                max_key: spans.last().map(|s| span_key(payload, s).to_vec()),
            },
        );
        for (i, s) in spans.iter().enumerate() {
            let key = span_key(payload, s);
            if key.len() > self.max_key {
                issues.push(Issue::error(Some(id), Some(self.label), format!("key {i} of {} bytes exceeds maximum key length {}", key.len(), self.max_key)));
            }
            if !in_bounds(key, f.lo.as_deref(), f.hi.as_deref()) {
                issues.push(Issue::error(Some(id), Some(self.label), format!("key {i} lies outside the key range of its parent separators")));
            }
            if let LeafValueRef::Overflow { first, len } = span_value(payload, s) {
                if (len as usize) <= self.max_inline {
                    issues.push(Issue::warning(Some(id), Some(self.label), format!("overflow value of {len} bytes could be inline")));
                }
                match chain_pages(self.src, first, len) {
                    Ok(chain) => {
                        for p in chain {
                            if !self.seen_in_tree.insert(p) {
                                issues.push(Issue::error(Some(p), Some(self.label), format!("page {} referenced twice (cycle or shared subtree inside one tree)", p.0)));
                                continue;
                            }
                            if seen_global.contains(p) {
                                continue;
                            }
                            seen_global.insert(p);
                            self.stats.pages += 1;
                            self.stats.overflow_pages += 1;
                        }
                    }
                    Err(e) if is_corruption(&e) => {
                        issues.push(corrupt_issue(&e, Some(id), Some(self.label)));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(Vec::new())
    }

    fn check_internal(
        &mut self,
        f: &Frame,
        page: &PageRef,
        seen_meta: &mut HashMap<PageId, NodeMeta>,
        issues: &mut Vec<Issue>,
    ) -> Result<Vec<Frame>> {
        let id = f.id;
        let (level, first_child, spans) = match internal_spans(id, &page.payload) {
            Ok(v) => v,
            Err(e) => return self.fail(e, id, issues),
        };
        if let Some(want) = f.expect_level
            && want != level {
                issues.push(Issue::error(
                    Some(id),
                    Some(self.label),
                    format!("internal node at level {level} where level {want} was expected (non-uniform depth)"),
                ));
                return Ok(Vec::new());
            }
        if f.is_root {
            self.stats.height = level.saturating_add(1);
        }
        self.stats.internal += 1;
        if page.payload.len() > self.cap {
            issues.push(Issue::error(
                Some(id),
                Some(self.label),
                format!("internal node of {} bytes exceeds node capacity {}", page.payload.len(), self.cap),
            ));
        }
        let payload: &[u8] = &page.payload;
        seen_meta.insert(
            id,
            NodeMeta {
                level,
                min_key: spans.first().map(|s| internal_span_key(payload, s).to_vec()),
                max_key: spans.last().map(|s| internal_span_key(payload, s).to_vec()),
            },
        );
        let mut prev: Option<&[u8]> = None;
        for (i, s) in spans.iter().enumerate() {
            let key = internal_span_key(payload, s);
            if key.len() > self.max_key {
                issues.push(Issue::error(
                    Some(id),
                    Some(self.label),
                    format!("separator {i} of {} bytes exceeds maximum key length {}", key.len(), self.max_key),
                ));
            }
            if !in_bounds(key, f.lo.as_deref(), f.hi.as_deref()) {
                issues.push(Issue::error(
                    Some(id),
                    Some(self.label),
                    format!("separator {i} lies outside the key range of its parent separators"),
                ));
            }
            if let Some(p) = prev
                && key <= p {
                    issues.push(Issue::error(
                        Some(id),
                        Some(self.label),
                        format!("separator keys out of order at separator {i}"),
                    ));
                }
            prev = Some(key);
        }
        let n = spans.len();
        let child_level = level.saturating_sub(1);
        let mut children = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let child = if i == 0 { first_child } else { spans[i - 1].child };
            let lo = if i == 0 { f.lo.clone() } else { Some(internal_span_key(payload, &spans[i - 1]).to_vec()) };
            let hi = if i < n { Some(internal_span_key(payload, &spans[i]).to_vec()) } else { f.hi.clone() };
            children.push(Frame { id: child, expect_level: Some(child_level), lo, hi, is_root: false });
        }
        Ok(children)
    }
}
