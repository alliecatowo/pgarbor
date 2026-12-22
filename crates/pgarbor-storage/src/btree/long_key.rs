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
//! long one are not in the tree in their own order; [`KeyIter`] reads such a group whole and sorts it.
//! `gc`, `doctor` and the page-level compare work on the stored form.
use std::borrow::Cow;
use std::ops::Bound;

use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::Result;
use sha2::{Digest, Sha256};

use super::bulk::{self, build_from_sorted};
use super::node::max_key_len;
use super::read::{self, RangeIter};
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
    page_size: u32,
    shared: usize,
    pairs: RangeIter<'a>,
    /// Pairs that share their first `shared` bytes, last one first.
    group: Vec<Pair>,
    /// The pair after the group.
    next: Option<Pair>,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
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
        let end = match upper {
            Bound::Included(b) | Bound::Excluded(b) if b.len() >= shared => {
                Some(prefix_upper_bound(&b[..shared]).map_or(Bound::Unbounded, Bound::Excluded))
            }
            _ => None,
        };
        let to = match &end {
            Some(end) => end.as_ref().map(Vec::as_slice),
            None => upper,
        };
        let pairs = RangeIter::new(src, root, from, to)?;
        let owned = |bound: Bound<&[u8]>| bound.map(<[u8]>::to_vec);
        Ok(KeyIter { page_size, shared, pairs, group: Vec::new(), next: None, lower: owned(lower), upper: owned(upper) })
    }

    fn within(&self, key: &[u8]) -> bool {
        let after = match &self.lower {
            Bound::Included(b) => key >= b.as_slice(),
            Bound::Excluded(b) => key > b.as_slice(),
            Bound::Unbounded => true,
        };
        after
            && match &self.upper {
                Bound::Included(b) => key <= b.as_slice(),
                Bound::Excluded(b) => key < b.as_slice(),
                Bound::Unbounded => true,
            }
    }

    fn pull(&mut self) -> Result<Option<Pair>> {
        match self.next.take() {
            Some(pair) => Ok(Some(pair)),
            None => self.pairs.next().transpose(),
        }
    }

    fn fill(&mut self) -> Result<Option<Pair>> {
        loop {
            if let Some(pair) = self.group.pop() {
                return Ok(Some(pair));
            }
            let Some(first) = self.pull()? else { return Ok(None) };
            if first.0.len() < self.shared {
                return Ok(Some(first));
            }
            let start = first.0[..self.shared].to_vec();
            let mut pair = Some(first);
            while let Some(found) = pair {
                if !found.0.starts_with(&start) {
                    self.next = Some(found);
                    break;
                }
                let whole = whole_pair(self.page_size, found)?;
                if self.within(&whole.0) {
                    self.group.push(whole);
                }
                pair = self.pairs.next().transpose()?;
            }
            self.group.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        }
    }
}

impl Iterator for KeyIter<'_> {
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

    fn check(sink: &MemSink, root: PageId, model: &BTreeMap<Vec<u8>, Vec<u8>>) {
        let all = |(k, v): (&Vec<u8>, &Vec<u8>)| (k.clone(), v.clone());
        assert_eq!(scan(sink, root, Bound::Unbounded, Bound::Unbounded), model.iter().map(all).collect::<Vec<_>>());
        for low in keys().iter().step_by(5) {
            assert_eq!(get(sink, root, low).expect("get"), model.get(low).cloned());
            for high in keys().iter().step_by(7).filter(|high| *high > low) {
                for (lower, upper) in [
                    (Bound::Included(low.as_slice()), Bound::Excluded(high.as_slice())),
                    (Bound::Excluded(low.as_slice()), Bound::Included(high.as_slice())),
                ] {
                    let expected: Vec<Pair> = model.range::<[u8], _>((lower, upper)).map(all).collect();
                    assert!(scan(sink, root, lower, upper) == expected, "{} to {} bytes", low.len(), high.len());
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
}
