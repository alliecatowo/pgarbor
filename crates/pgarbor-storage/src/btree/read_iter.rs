//! Ascending (`RangeIter`) and descending (`RevIter`) B+tree range iterators.

use super::{
    beyond_upper, child_index, child_of, descend, load_node, materialize, too_deep, Frame, Loaded,
    MAX_DEPTH,
};
#[cfg(doc)]
use super::get;
use crate::btree::node::{internal_span_key, span_key, span_value, InternalSpan, LeafSpan};
use crate::format::page::PageRef;
use crate::pager::PageSource;
use pgarbor_common::{PageId, Result};
use std::ops::Bound;
use std::sync::Arc;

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
