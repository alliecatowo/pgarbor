//! Ordered merge iterators and bound helpers for [`super::Overlay`].

use std::cmp::Ordering;
use std::collections::btree_map;
use std::iter::Peekable;
use std::ops::Bound;

use pgarbor_common::{KvIter, Result};
use pgarbor_storage::batch::SortedRun;

use super::is_in_deleted_ranges;

/// Cursor merging one or more overlapping [`SortedRun`] slices in forward or reverse order.
/// When equal keys appear in multiple runs, the run with the highest index (most recent) wins.
pub(super) struct RunsCursor<'a> {
    active: Vec<(usize, &'a SortedRun, usize, usize)>,
    rev: bool,
}

impl<'a> RunsCursor<'a> {
    pub(super) fn new(runs: &'a [SortedRun], lower: Bound<&[u8]>, upper: Bound<&[u8]>, rev: bool) -> Self {
        let mut active = Vec::new();
        for (idx, run) in runs.iter().enumerate() {
            let r = run.slice_bounds(lower, upper);
            if !r.is_empty() {
                active.push((idx, run, r.start, r.end));
            }
        }
        Self { active, rev }
    }

    pub(super) fn peek_key(&self) -> Option<&'a [u8]> {
        let mut best: Option<&'a [u8]> = None;
        for &(_, run, pos, end) in &self.active {
            if pos >= end {
                continue;
            }
            let k = if self.rev { run.key_at(end - 1) } else { run.key_at(pos) };
            let take = match best {
                None => true,
                Some(b) if self.rev => k > b,
                Some(b) => k < b,
            };
            if take {
                best = Some(k);
            }
        }
        best
    }

    pub(super) fn take_eq(&mut self, key: &[u8]) -> Option<&'a [u8]> {
        let mut winner: Option<(usize, &'a [u8])> = None;
        for &mut (idx, run, ref mut pos, ref mut end) in &mut self.active {
            if *pos >= *end {
                continue;
            }
            let cur_i = if self.rev { *end - 1 } else { *pos };
            if run.key_at(cur_i) == key {
                let v = run.val_at(cur_i);
                if winner.is_none_or(|(wi, _)| idx >= wi) {
                    winner = Some((idx, v));
                }
                if self.rev {
                    *end -= 1;
                } else {
                    *pos += 1;
                }
            }
        }
        self.active.retain(|(_, _, pos, end)| pos < end);
        winner.map(|(_, v)| v)
    }
}

pub(super) struct FullMergeIter<'a> {
    pub(super) base: Peekable<KvIter<'a>>,
    pub(super) over: Peekable<btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>,
    pub(super) runs: RunsCursor<'a>,
    pub(super) deletes: &'a [(Vec<u8>, Vec<u8>)],
    pub(super) failed: bool,
}

impl<'a> Iterator for FullMergeIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            while let Some(Ok((bk, _))) = self.base.peek() {
                if is_in_deleted_ranges(self.deletes, bk) {
                    let _ = self.base.next();
                } else {
                    break;
                }
            }
            if matches!(self.base.peek(), Some(Err(_))) {
                self.failed = true;
                return self.base.next();
            }
            let base_key = self.base.peek().and_then(|r| r.as_ref().ok()).map(|(k, _)| k.as_slice());
            let run_key = self.runs.peek_key();
            let over_key = self.over.peek().map(|(k, _)| k.as_slice());
            let key = [base_key, run_key, over_key].into_iter().flatten().min()?.to_vec();
            let base_item = match base_key {
                Some(k) if k == key => self.base.next(),
                _ => None,
            };
            let run_val = self.runs.take_eq(&key);
            let over_item = self.over.next_if(|(k, _)| **k == key);
            if let Some((_, entry)) = over_item {
                if let Some(v) = entry {
                    return Some(Ok((key, v.clone())));
                }
                continue;
            }
            if let Some(v) = run_val {
                return Some(Ok((key, v.to_vec())));
            }
            if let Some(item) = base_item {
                return Some(item);
            }
        }
    }
}

type RevOverlayRange<'a> = Peekable<std::iter::Rev<btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>>;
type OwnedBoundPair = (Bound<Vec<u8>>, Bound<Vec<u8>>);

pub(super) struct FullMergeRevIter<'a> {
    pub(super) base: Peekable<KvIter<'a>>,
    pub(super) over: RevOverlayRange<'a>,
    pub(super) runs: RunsCursor<'a>,
    pub(super) deletes: &'a [(Vec<u8>, Vec<u8>)],
    pub(super) failed: bool,
}

impl<'a> Iterator for FullMergeRevIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            while let Some(Ok((bk, _))) = self.base.peek() {
                if is_in_deleted_ranges(self.deletes, bk) {
                    let _ = self.base.next();
                } else {
                    break;
                }
            }
            if matches!(self.base.peek(), Some(Err(_))) {
                self.failed = true;
                return self.base.next();
            }
            let base_key = self.base.peek().and_then(|r| r.as_ref().ok()).map(|(k, _)| k.as_slice());
            let run_key = self.runs.peek_key();
            let over_key = self.over.peek().map(|(k, _)| k.as_slice());
            let key = [base_key, run_key, over_key].into_iter().flatten().max()?.to_vec();
            let base_item = match base_key {
                Some(k) if k == key => self.base.next(),
                _ => None,
            };
            let run_val = self.runs.take_eq(&key);
            let over_item = self.over.next_if(|(k, _)| **k == key);
            if let Some((_, entry)) = over_item {
                if let Some(v) = entry {
                    return Some(Ok((key, v.clone())));
                }
                continue;
            }
            if let Some(v) = run_val {
                return Some(Ok((key, v.to_vec())));
            }
            if let Some(item) = base_item {
                return Some(item);
            }
        }
    }
}

/// Owned copy of the bounds, or `None` when the range is empty (inverted, or both ends excluded
/// at the same key). Mirrors `WriteBatch::range`, so `BTreeMap::range` is never asked to panic.
pub(super) fn owned_bounds(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Option<OwnedBoundPair> {
    let lower = lower.map(|b| b.to_vec());
    let upper = upper.map(|b| b.to_vec());
    if bounds_are_empty(&lower, &upper) { None } else { Some((lower, upper)) }
}

fn bounds_are_empty(lower: &Bound<Vec<u8>>, upper: &Bound<Vec<u8>>) -> bool {
    match (lower, upper) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a > b
                || (a == b
                    && (matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_))))
        }
        _ => false,
    }
}

/// Two-way ordered merge of the base scan and the overlay range (see `merge_scan`).
pub(super) struct MergeIter<'a> {
    pub(super) base: Peekable<KvIter<'a>>,
    pub(super) over: Peekable<btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>,
    pub(super) failed: bool,
}

/// What the next step of the merge does, decided while the peeked heads are borrowed.
enum MergeStep {
    Done,
    BaseErr,
    Base,
    Over,
    Both,
}

impl<'a> Iterator for MergeIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let step = match (self.base.peek(), self.over.peek()) {
                (None, None) => MergeStep::Done,
                (Some(Err(_)), _) => MergeStep::BaseErr,
                (Some(Ok(_)), None) => MergeStep::Base,
                (None, Some(_)) => MergeStep::Over,
                (Some(Ok((bk, _))), Some((ok, _))) => match bk.as_slice().cmp(ok.as_slice()) {
                    Ordering::Less => MergeStep::Base,
                    Ordering::Greater => MergeStep::Over,
                    Ordering::Equal => MergeStep::Both,
                },
            };
            match step {
                MergeStep::Done => return None,
                MergeStep::BaseErr => {
                    self.failed = true;
                    return self.base.next();
                }
                MergeStep::Base => return self.base.next(),
                MergeStep::Over => {
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone with no base counterpart: nothing to emit
                }
                MergeStep::Both => {
                    // overlay wins over the base entry with the same key
                    let _ = self.base.next();
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone: the key is deleted, skip both
                }
            }
        }
    }
}

/// Two-way descending ordered merge of a reverse base scan and the reverse overlay range (see
/// `merge_scan_rev`).
pub(super) struct MergeRevIter<'a> {
    pub(super) base: Peekable<KvIter<'a>>,
    pub(super) over: RevOverlayRange<'a>,
    pub(super) failed: bool,
}

impl<'a> Iterator for MergeRevIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let step = match (self.base.peek(), self.over.peek()) {
                (None, None) => MergeStep::Done,
                (Some(Err(_)), _) => MergeStep::BaseErr,
                (Some(Ok(_)), None) => MergeStep::Base,
                (None, Some(_)) => MergeStep::Over,
                (Some(Ok((bk, _))), Some((ok, _))) => match bk.as_slice().cmp(ok.as_slice()) {
                    Ordering::Greater => MergeStep::Base,
                    Ordering::Less => MergeStep::Over,
                    Ordering::Equal => MergeStep::Both,
                },
            };
            match step {
                MergeStep::Done => return None,
                MergeStep::BaseErr => {
                    self.failed = true;
                    return self.base.next();
                }
                MergeStep::Base => return self.base.next(),
                MergeStep::Over => {
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone with no base counterpart: nothing to emit
                }
                MergeStep::Both => {
                    // overlay wins over the base entry with the same key
                    let _ = self.base.next();
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone: the key is deleted, skip both
                }
            }
        }
    }
}
