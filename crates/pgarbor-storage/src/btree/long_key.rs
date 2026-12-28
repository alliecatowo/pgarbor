//! Keys longer than a node takes ([`max_key_len`]): CONTRACT, amendment `pgarbor-storage-long-keys`.
//!
//! PostgreSQL compresses an index value before it checks the size of the entry, so an entry may hold a
//! value of any length that compresses well. The tree stores such a key under a stand-in of one byte
//! more than the longest ordinary key, which tells the two apart:
//! ```text
//! stand-in key := key[..max_key_len + 1 - 32] | SHA-256(key)
//! value        := key_len u32 LE | key | value
//! ```
//! The functions here take and return whole keys. Keys that share the first [`shared_len`] bytes with a
//! long one are not in the tree in their own order. Only the stand-ins are out of place, so [`KeyIter`]
//! first looks through the keys of such a group for them, and then merges them into the other pairs as it
//! streams those. It keeps the whole keys of the long ones and no other part of the group.
//! `gc`, `doctor` and the page-level compare work on the stored form.
use std::borrow::Cow;
use std::ops::Bound;

use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::Result;
use sha2::{Digest, Sha256};

use super::bulk::{self, build_from_sorted};
use super::node::max_key_len;
use super::read::{self, RangeIter, RevIter};
use super::{delete as raw_delete, insert, DeleteResult, PutResult, RangeDeleteResult};
use crate::batch::WriteBatch;
use crate::error;
use crate::pager::{PageSink, PageSource};
use pgarbor_common::PageId;

type Pair = (Vec<u8>, Vec<u8>);

const DIGEST_LEN: usize = 32;

/// Length of the longest key a node takes: a stand-in.
pub fn max_stored_key_len(page_size: u32) -> usize {
    max_key_len(page_size) + 1
}

/// Bytes of a long key that its stand-in starts with.
fn shared_len(page_size: u32) -> usize {
    max_stored_key_len(page_size) - DIGEST_LEN
}

/// Whether `key` is stored under a stand-in.
pub fn is_long(page_size: u32, key: &[u8]) -> bool {
    key.len() > max_key_len(page_size)
}

/// The key that `key` is stored under.
fn stored_key(page_size: u32, key: &[u8]) -> Cow<'_, [u8]> {
    if !is_long(page_size, key) {
        return Cow::Borrowed(key);
    }
    let mut stored = Vec::with_capacity(max_stored_key_len(page_size));
    stored.extend_from_slice(&key[..shared_len(page_size)]);
    stored.extend_from_slice(&Sha256::digest(key));
    Cow::Owned(stored)
}

/// What is stored for `key` and `value`.
fn stored_value<'v>(page_size: u32, key: &[u8], value: &'v [u8]) -> Result<Cow<'v, [u8]>> {
    if !is_long(page_size, key) {
        return Ok(Cow::Borrowed(value));
    }
    let len = u32::try_from(key.len()).map_err(|_| error::key_too_large(key.len(), u32::MAX as usize))?;
    let mut stored = Vec::with_capacity(4 + key.len() + value.len());
    stored.extend_from_slice(&len.to_le_bytes());
    stored.extend_from_slice(key);
    stored.extend_from_slice(value);
    Ok(Cow::Owned(stored))
}

/// The key and value that the pair of the tree stands for.
fn whole_pair(page_size: u32, (stored, mut value): Pair) -> Result<Pair> {
    if !is_long(page_size, &stored) {
        return Ok((stored, value));
    }
    let damaged = || error::corrupt("invalid entry of a long key");
    let (len, rest) = value.split_first_chunk::<4>().ok_or_else(damaged)?;
    let len = u32::from_le_bytes(*len) as usize;
    let key = rest.get(..len).ok_or_else(damaged)?.to_vec();
    if !is_long(page_size, &key) || *stored_key(page_size, &key) != *stored {
        return Err(damaged());
    }
    value.drain(..4 + len);
    Ok((key, value))
}

pub fn get(src: &dyn PageSource, root: PageId, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let page_size = src.page_size();
    let stored = stored_key(page_size, key);
    let Some(value) = read::get(src, root, &stored)? else { return Ok(None) };
    if !is_long(page_size, key) {
        return Ok(Some(value));
    }
    let (found, value) = whole_pair(page_size, (stored.into_owned(), value))?;
    Ok((found == key).then_some(value))
}

/// `long` is set when the key needed a stand-in: the file then needs a feature flag.
pub fn put(sink: &mut dyn PageSink, root: PageId, key: &[u8], value: &[u8], long: &mut bool) -> Result<PutResult> {
    let page_size = sink.page_size();
    *long |= is_long(page_size, key);
    insert::put(sink, root, &stored_key(page_size, key), &stored_value(page_size, key, value)?)
}

pub fn delete(sink: &mut dyn PageSink, root: PageId, key: &[u8]) -> Result<DeleteResult> {
    let page_size = sink.page_size();
    raw_delete::delete(sink, root, &stored_key(page_size, key))
}

/// Delete every key within the bounds.
pub fn delete_range(sink: &mut dyn PageSink, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<RangeDeleteResult> {
    let page_size = sink.page_size();
    // A bound that ends before the digest starts divides the stored keys as it divides the whole ones.
    let exact = |bound: &Bound<&[u8]>| match bound {
        Bound::Included(b) | Bound::Excluded(b) => b.len() < shared_len(page_size),
        Bound::Unbounded => true,
    };
    if exact(&lower) && exact(&upper) {
        return raw_delete::delete_range(sink, root, lower, upper);
    }
    const BATCH: usize = 1024;
    let mut done = RangeDeleteResult { root, deleted: 0 };
    loop {
        let keys = KeyIter::new(&*sink, done.root, lower, upper)?.take(BATCH).map(|p| p.map(|(key, _)| key)).collect::<Result<Vec<_>>>()?;
        for key in &keys {
            done.root = delete(sink, done.root, key)?.root;
            done.deleted += 1;
        }
        if keys.len() < BATCH {
            return Ok(done);
        }
    }
}

/// Apply every operation of `batch` to the tree at `root`.
pub fn apply_batch(sink: &mut dyn PageSink, root: PageId, batch: &WriteBatch, long: &mut bool) -> Result<PageId> {
    let page_size = sink.page_size();
    if !batch.iter().any(|(key, _)| is_long(page_size, key)) {
        return bulk::apply_batch(sink, root, batch);
    }
    *long = true;
    let mut stored = WriteBatch::new();
    for (key, value) in batch.iter() {
        match value {
            Some(value) => stored.put(&stored_key(page_size, key), &stored_value(page_size, key, value)?),
            None => stored.delete(&stored_key(page_size, key)),
        }
    }
    bulk::apply_batch(sink, root, &stored)
}

/// Build a new tree from pairs with strictly ascending keys.
pub fn build(sink: &mut dyn PageSink, items: &mut dyn Iterator<Item = Result<Pair>>, long: &mut bool) -> Result<PageId> {
    let page_size = sink.page_size();
    let mut items = StoredOrder { page_size, shared: shared_len(page_size), items, group: Vec::new(), next: None, last: None, long };
    build_from_sorted(sink, &mut items)
}

/// The stored form of pairs with ascending keys, in the order of the stored keys.
struct StoredOrder<'a> {
    page_size: u32,
    shared: usize,
    items: &'a mut dyn Iterator<Item = Result<Pair>>,
    /// Pairs that share their first `shared` bytes, last one first.
    group: Vec<Pair>,
    /// The pair after the group.
    next: Option<Pair>,
    /// The whole key of the last pair, while it is long enough to be put into another order here.
    last: Option<Vec<u8>>,
    long: &'a mut bool,
}

impl StoredOrder<'_> {
    fn pull(&mut self) -> Result<Option<Pair>> {
        if let Some(pair) = self.next.take() {
            return Ok(Some(pair));
        }
        let Some((key, value)) = self.items.next().transpose()? else { return Ok(None) };
        // The builder checks the order of the stored keys only.
        if self.last.as_ref().is_some_and(|last| *last >= key) {
            return Err(pgarbor_common::PgError::internal("bulk build input keys are not strictly ascending"));
        }
        self.last = (key.len() >= self.shared).then(|| key.clone());
        Ok(Some((key, value)))
    }

    fn fill(&mut self) -> Result<Option<Pair>> {
        if let Some(pair) = self.group.pop() {
            return Ok(Some(pair));
        }
        let Some(first) = self.pull()? else { return Ok(None) };
        if first.0.len() < self.shared {
            return Ok(Some(first));
        }
        let start = first.0[..self.shared].to_vec();
        let mut pair = Some(first);
        while let Some((key, value)) = pair {
            if !key.starts_with(&start) {
                self.next = Some((key, value));
                break;
            }
            *self.long |= is_long(self.page_size, &key);
            let stored = (stored_key(self.page_size, &key).into_owned(), stored_value(self.page_size, &key, &value)?.into_owned());
            self.group.push(stored);
            pair = self.pull()?;
        }
        self.group.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        Ok(self.group.pop())
    }
}

impl Iterator for StoredOrder<'_> {
    type Item = Result<Pair>;
    fn next(&mut self) -> Option<Self::Item> {
        self.fill().transpose()
    }
}

/// The pairs of a tree within bounds, in the order of their whole keys.
pub struct KeyIter<'a> {
    src: &'a dyn PageSource,
    root: PageId,
    page_size: u32,
    shared: usize,
    /// The pairs outside a group of keys that share their first `shared` bytes.
    pairs: RangeIter<'a>,
    /// The group being read.
    group: Option<Group<'a>>,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    /// Where `pairs` ends.
    end: Bound<Vec<u8>>,
}

/// The pairs of one group that are still to come.
struct Group<'a> {
    /// Over the stored pairs of the group; the stand-ins among them are passed over.
    ordinary: RangeIter<'a>,
    /// The next ordinary pair.
    next: Option<Pair>,
    /// The whole keys of the long ones, last one first.
    long: Vec<Vec<u8>>,
}

fn borrowed(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    bound.as_ref().map(Vec::as_slice)
}

impl<'a> KeyIter<'a> {
    pub fn new(src: &'a dyn PageSource, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KeyIter<'a>> {
        let page_size = src.page_size();
        let shared = shared_len(page_size);
        // Bounds that reach into the digest: read the whole group they fall into.
        let from = match lower {
            Bound::Included(b) | Bound::Excluded(b) if b.len() >= shared => Bound::Included(&b[..shared]),
            other => other,
        };
        let owned = |bound: Bound<&[u8]>| bound.map(<[u8]>::to_vec);
        let end = match upper {
            Bound::Included(b) | Bound::Excluded(b) if b.len() >= shared => {
                prefix_upper_bound(&b[..shared]).map_or(Bound::Unbounded, Bound::Excluded)
            }
            other => owned(other),
        };
        let pairs = RangeIter::new(src, root, from, borrowed(&end))?;
        Ok(KeyIter { src, root, page_size, shared, pairs, group: None, lower: owned(lower), upper: owned(upper), end })
    }

    fn after_lower(&self, key: &[u8]) -> bool {
        match &self.lower {
            Bound::Included(b) => key >= b.as_slice(),
            Bound::Excluded(b) => key > b.as_slice(),
            Bound::Unbounded => true,
        }
    }

    fn before_upper(&self, key: &[u8]) -> bool {
        match &self.upper {
            Bound::Included(b) => key <= b.as_slice(),
            Bound::Excluded(b) => key < b.as_slice(),
            Bound::Unbounded => true,
        }
    }

    /// Start on the group of the keys that begin with `start`, and move `pairs` past it.
    fn enter(&mut self, start: &[u8]) -> Result<()> {
        let page_size = self.page_size;
        let past = prefix_upper_bound(start);
        let group_end = past.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut long = Vec::new();
        let mut all = RangeIter::new(self.src, self.root, Bound::Included(start), group_end)?;
        while let Some(found) = all.advance_loading(&|key| is_long(page_size, key))? {
            if is_long(page_size, &found.0) {
                let (key, _) = whole_pair(page_size, found)?;
                if self.after_lower(&key) && self.before_upper(&key) {
                    long.push(key);
                }
            }
        }
        long.sort_unstable_by(|a, b| b.cmp(a));
        // An ordinary key is stored as it is, so those below the lower bound can be left out at once.
        let from = match &self.lower {
            Bound::Included(b) | Bound::Excluded(b) if !is_long(page_size, b) && b.as_slice() > start => borrowed(&self.lower),
            _ => Bound::Included(start),
        };
        let ordinary = RangeIter::new(self.src, self.root, from, group_end)?;
        match past {
            Some(past) => self.pairs = RangeIter::new(self.src, self.root, Bound::Included(&past), borrowed(&self.end))?,
            None => self.pairs.done = true,
        }
        let mut group = Group { ordinary, next: None, long };
        group.next = self.ordinary(&mut group.ordinary)?;
        self.group = Some(group);
        Ok(())
    }

    /// The next ordinary pair of a group within the bounds.
    fn ordinary(&self, group: &mut RangeIter<'a>) -> Result<Option<Pair>> {
        let page_size = self.page_size;
        while let Some(pair) = group.advance_loading(&|key| !is_long(page_size, key))? {
            if is_long(page_size, &pair.0) || !self.after_lower(&pair.0) {
                continue;
            }
            return Ok(self.before_upper(&pair.0).then_some(pair));
        }
        Ok(None)
    }

    /// The next pair of `group`, in the order of the whole keys.
    fn merge(&self, group: &mut Group<'a>) -> Result<Option<Pair>> {
        let long_first = match (group.long.last(), &group.next) {
            (Some(long), Some((key, _))) => long < key,
            (long, _) => long.is_some(),
        };
        if long_first {
            let Some(key) = group.long.pop() else { return Ok(None) };
            let value = get(self.src, self.root, &key)?.ok_or_else(|| error::corrupt("invalid entry of a long key"))?;
            return Ok(Some((key, value)));
        }
        let Some(pair) = group.next.take() else { return Ok(None) };
        group.next = self.ordinary(&mut group.ordinary)?;
        Ok(Some(pair))
    }

    fn fill(&mut self) -> Result<Option<Pair>> {
        loop {
            if let Some(mut group) = self.group.take() {
                if let Some(pair) = self.merge(&mut group)? {
                    self.group = Some(group);
                    return Ok(Some(pair));
                }
            }
            let shared = self.shared;
            let Some(found) = self.pairs.advance_loading(&|key| key.len() < shared)? else { return Ok(None) };
            if found.0.len() < shared {
                return Ok(Some(found));
            }
            self.enter(&found.0[..shared])?;
        }
    }
}

impl Iterator for KeyIter<'_> {
    type Item = Result<Pair>;
    fn next(&mut self) -> Option<Self::Item> {
        self.fill().transpose()
    }
}

/// The pairs of a tree within bounds, in descending order of their whole keys.
pub struct RevKeyIter<'a> {
    src: &'a dyn PageSource,
    root: PageId,
    page_size: u32,
    shared: usize,
    /// The pairs outside a group of keys that share their first `shared` bytes.
    pairs: RevIter<'a>,
    /// The group being read.
    group: Option<RevGroup<'a>>,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    /// Where `pairs` begins (lower bound).
    start: Bound<Vec<u8>>,
}

/// The pairs of one group that are still to come, in descending order.
struct RevGroup<'a> {
    /// Over the stored pairs of the group; the stand-ins among them are passed over.
    ordinary: RevIter<'a>,
    /// The next ordinary pair.
    next: Option<Pair>,
    /// The whole keys of the long ones, last (largest) one first.
    long: Vec<Vec<u8>>,
}

impl<'a> RevKeyIter<'a> {
    pub fn new(src: &'a dyn PageSource, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<RevKeyIter<'a>> {
        let page_size = src.page_size();
        let shared = shared_len(page_size);
        let owned = |bound: Bound<&[u8]>| bound.map(<[u8]>::to_vec);
        // Bounds that reach into the digest: read the whole group they fall into.
        let start = match lower {
            Bound::Included(b) | Bound::Excluded(b) if b.len() >= shared => Bound::Included(b[..shared].to_vec()),
            other => owned(other),
        };
        let past_storage;
        let end = match upper {
            Bound::Included(b) | Bound::Excluded(b) if b.len() >= shared => {
                match prefix_upper_bound(&b[..shared]) {
                    Some(past) => {
                        past_storage = past;
                        Bound::Excluded(past_storage.as_slice())
                    }
                    None => Bound::Unbounded,
                }
            }
            other => other,
        };
        let pairs = RevIter::new(src, root, borrowed(&start), end)?;
        Ok(RevKeyIter { src, root, page_size, shared, pairs, group: None, lower: owned(lower), upper: owned(upper), start })
    }

    fn after_lower(&self, key: &[u8]) -> bool {
        match &self.lower {
            Bound::Included(b) => key >= b.as_slice(),
            Bound::Excluded(b) => key > b.as_slice(),
            Bound::Unbounded => true,
        }
    }

    fn before_upper(&self, key: &[u8]) -> bool {
        match &self.upper {
            Bound::Included(b) => key <= b.as_slice(),
            Bound::Excluded(b) => key < b.as_slice(),
            Bound::Unbounded => true,
        }
    }

    /// Start on the group of the keys that begin with `start`, and move `pairs` strictly below it.
    fn enter(&mut self, start: &[u8]) -> Result<()> {
        let page_size = self.page_size;
        let past = prefix_upper_bound(start);
        let group_end = past.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut long = Vec::new();
        let mut all = RevIter::new(self.src, self.root, Bound::Included(start), group_end)?;
        while let Some(found) = all.advance_loading(&|key| is_long(page_size, key))? {
            if is_long(page_size, &found.0) {
                let (key, _) = whole_pair(page_size, found)?;
                if self.after_lower(&key) && self.before_upper(&key) {
                    long.push(key);
                }
            }
        }
        long.sort_unstable();
        // Ordinary keys are stored as they are, so bounds that stay ordinary narrow the group scan directly.
        let from = match &self.lower {
            Bound::Included(b) | Bound::Excluded(b) if !is_long(page_size, b) && b.as_slice() > start => borrowed(&self.lower),
            _ => Bound::Included(start),
        };
        let to = match &self.upper {
            Bound::Included(b) | Bound::Excluded(b) if !is_long(page_size, b) && b.as_slice().starts_with(start) => borrowed(&self.upper),
            _ => group_end,
        };
        let ordinary = RevIter::new(self.src, self.root, from, to)?;
        match &self.start {
            Bound::Included(s) | Bound::Excluded(s) if s.as_slice() >= start => self.pairs.done = true,
            _ => self.pairs = RevIter::new(self.src, self.root, borrowed(&self.start), Bound::Excluded(start))?,
        }
        let mut group = RevGroup { ordinary, next: None, long };
        group.next = self.ordinary(&mut group.ordinary)?;
        self.group = Some(group);
        Ok(())
    }

    /// The next ordinary pair of a group within the bounds, in descending order.
    fn ordinary(&self, group: &mut RevIter<'a>) -> Result<Option<Pair>> {
        let page_size = self.page_size;
        while let Some(pair) = group.advance_loading(&|key| !is_long(page_size, key))? {
            if is_long(page_size, &pair.0) || !self.before_upper(&pair.0) {
                continue;
            }
            return Ok(self.after_lower(&pair.0).then_some(pair));
        }
        Ok(None)
    }

    /// The next pair of `group`, in descending order of the whole keys.
    fn merge(&self, group: &mut RevGroup<'a>) -> Result<Option<Pair>> {
        let long_first = match (group.long.last(), &group.next) {
            (Some(long), Some((key, _))) => long > key,
            (long, _) => long.is_some(),
        };
        if long_first {
            let Some(key) = group.long.pop() else { return Ok(None) };
            let value = get(self.src, self.root, &key)?.ok_or_else(|| error::corrupt("invalid entry of a long key"))?;
            return Ok(Some((key, value)));
        }
        let Some(pair) = group.next.take() else { return Ok(None) };
        group.next = self.ordinary(&mut group.ordinary)?;
        Ok(Some(pair))
    }

    fn fill(&mut self) -> Result<Option<Pair>> {
        loop {
            if let Some(mut group) = self.group.take() {
                if let Some(pair) = self.merge(&mut group)? {
                    self.group = Some(group);
                    return Ok(Some(pair));
                }
            }
            let shared = self.shared;
            let Some(found) = self.pairs.advance_loading(&|key| key.len() < shared)? else { return Ok(None) };
            if found.0.len() < shared {
                return Ok(Some(found));
            }
            self.enter(&found.0[..shared])?;
        }
    }
}

impl Iterator for RevKeyIter<'_> {
    type Item = Result<Pair>;
    fn next(&mut self) -> Option<Self::Item> {
        self.fill().transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::insert::tests::MemSink;
    use std::collections::BTreeMap;

    const PS: u32 = 4096;

    /// Keys around the limit: short ones, long ones, and groups that share the start of their stand-ins.
    fn keys() -> Vec<Vec<u8>> {
        let shared = shared_len(PS);
        let mut keys = vec![b"a".to_vec(), vec![5; shared - 1], vec![9; 3]];
        for fill in [3u8, 5, 0xff] {
            for len in [shared, shared + 1, max_key_len(PS), max_key_len(PS) + 1, 3 * max_key_len(PS), 40_000] {
                for tail in [0u8, 1, 0x80, 0xff] {
                    let mut key = vec![fill; len];
                    key.push(tail);
                    keys.push(key);
                }
            }
        }
        keys
    }

    fn scan(sink: &MemSink, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Vec<Pair> {
        KeyIter::new(sink, root, lower, upper).expect("scan").collect::<Result<_>>().expect("pairs")
    }

    fn scan_rev(sink: &MemSink, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Vec<Pair> {
        RevKeyIter::new(sink, root, lower, upper).expect("scan_rev").collect::<Result<_>>().expect("pairs")
    }

    fn check(sink: &MemSink, root: PageId, model: &BTreeMap<Vec<u8>, Vec<u8>>) {
        let expected_all: Vec<(&[u8], &[u8])> = model.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
        let got_all = scan(sink, root, Bound::Unbounded, Bound::Unbounded);
        assert!(got_all.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected_all.iter().copied()));
        let got_all_rev = scan_rev(sink, root, Bound::Unbounded, Bound::Unbounded);
        assert!(got_all_rev.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected_all.iter().rev().copied()));
        let all_keys = keys();
        for low in all_keys.iter().step_by(5) {
            assert_eq!(get(sink, root, low).expect("get").as_deref(), model.get(low).map(Vec::as_slice));
            for high in all_keys.iter().step_by(7).filter(|high| *high > low) {
                for (lower, upper) in [
                    (Bound::Included(low.as_slice()), Bound::Excluded(high.as_slice())),
                    (Bound::Excluded(low.as_slice()), Bound::Included(high.as_slice())),
                    (Bound::Included(high.as_slice()), Bound::Included(low.as_slice())),
                ] {
                    let expected: Vec<(&[u8], &[u8])> = match (lower, upper) {
                        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) if a > b => Vec::new(),
                        _ => model.range::<[u8], _>((lower, upper)).map(|(k, v)| (k.as_slice(), v.as_slice())).collect(),
                    };
                    let got = scan(sink, root, lower, upper);
                    assert!(
                        got.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected.iter().copied()),
                        "{} to {} bytes",
                        low.len(),
                        high.len(),
                    );
                    let got_rev = scan_rev(sink, root, lower, upper);
                    assert!(
                        got_rev.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).eq(expected.iter().rev().copied()),
                        "rev {} to {} bytes",
                        low.len(),
                        high.len(),
                    );
                }
            }
        }
    }

    #[test]
    fn long_keys_read_back_in_order() {
        let mut sink = MemSink::new(PS);
        let mut root = PageId::NONE;
        let mut model = BTreeMap::new();
        let mut long = false;
        for (i, key) in keys().into_iter().enumerate() {
            root = put(&mut sink, root, &key, &vec![i as u8; i * 40], &mut long).expect("put").root;
            model.insert(key, vec![i as u8; i * 40]);
        }
        assert!(long);
        check(&sink, root, &model);
        for key in keys().iter().step_by(3) {
            let gone = delete(&mut sink, root, key).expect("delete");
            assert_eq!(gone.existed, model.remove(key).is_some());
            root = gone.root;
        }
        check(&sink, root, &model);
        let (low, high) = (vec![5; 2 * max_key_len(PS)], vec![0xff; 2 * max_key_len(PS)]);
        let gone = delete_range(&mut sink, root, Bound::Included(&low), Bound::Excluded(&high)).expect("delete_range");
        let before = model.len();
        model.retain(|key, _| *key < low || *key >= high);
        assert_eq!(gone.deleted as usize, before - model.len());
        check(&sink, gone.root, &model);
    }

    #[test]
    fn builds_and_batches_take_long_keys() {
        let model: BTreeMap<Vec<u8>, Vec<u8>> = keys().into_iter().map(|key| (key.clone(), key[..1].to_vec())).collect();
        let mut sink = MemSink::new(PS);
        let mut long = false;
        let root = build(&mut sink, &mut model.clone().into_iter().map(Ok), &mut long).expect("build");
        assert!(long);
        check(&sink, root, &model);
        let mut batch = WriteBatch::new();
        let mut changed = model.clone();
        for (i, key) in keys().iter().enumerate() {
            match i % 3 {
                0 => { batch.delete(key); changed.remove(key); }
                1 => { batch.put(key, b"new"); changed.insert(key.clone(), b"new".to_vec()); }
                _ => {}
            }
        }
        let root = apply_batch(&mut sink, root, &batch, &mut long).expect("apply");
        check(&sink, root, &changed);
        let mut unordered = vec![Ok((vec![7; 5000], Vec::new())), Ok((vec![6; 5000], Vec::new()))].into_iter();
        assert!(build(&mut MemSink::new(PS), &mut unordered, &mut long).is_err());
    }

    /// Counts the pages read from a tree.
    struct Counted<'a>(&'a MemSink, std::sync::atomic::AtomicUsize);

    impl PageSource for Counted<'_> {
        fn page_size(&self) -> u32 {
            self.0.page_size()
        }
        fn read_page(&self, id: PageId) -> Result<crate::format::page::PageRef> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.read_page(id)
        }
    }

    #[test]
    fn the_first_pair_of_a_group_does_not_load_the_values_of_the_others() {
        let mut sink = MemSink::new(PS);
        let mut root = PageId::NONE;
        let mut long = false;
        let key = |i: u8| [vec![1; shared_len(PS)], vec![i]].concat();
        for i in 0..100 {
            root = put(&mut sink, root, &key(i), &vec![i; 65_536], &mut long).expect("put").root;
        }
        assert!(!long);
        let counted = Counted(&sink, Default::default());
        let first = KeyIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).expect("scan").next();
        assert!(first.expect("a pair").expect("read").0 == key(0));
        // One value takes 17 pages, all of them 1700.
        let read = counted.1.into_inner();
        assert!(read < 300, "{read} pages read");
    }

    #[test]
    fn the_last_pair_of_a_group_does_not_load_the_values_of_the_others() {
        let mut sink = MemSink::new(PS);
        let mut root = PageId::NONE;
        let mut long = false;
        let key = |i: u8| [vec![1; shared_len(PS)], vec![i]].concat();
        for i in 0..100 {
            root = put(&mut sink, root, &key(i), &vec![i; 65_536], &mut long).expect("put").root;
        }
        assert!(!long);
        let counted = Counted(&sink, Default::default());
        let last = RevKeyIter::new(&counted, root, Bound::Unbounded, Bound::Unbounded).expect("scan_rev").next();
        assert!(last.expect("a pair").expect("read").0 == key(99));
        // One value takes 17 pages, all of them 1700.
        let read = counted.1.into_inner();
        assert!(read < 300, "{read} pages read");
    }
}
