//! Ordered key/value contract between the transactional core and SQL layers (ARCH-06).
use crate::error::Result;
use std::collections::BTreeMap;
use std::ops::Bound;

/// Boxed ascending iterator of `(key, value)` pairs.
pub type KvIter<'a> = Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>;

/// Callback invoked for each `(key, value)` pair by [`KvRead::visit_range`].
pub type RangeVisitor<'a> = &'a mut (dyn FnMut(&[u8], &[u8]) -> Result<bool> + 'a);

/// Read access to an ordered byte keyspace (bytewise key order).
pub trait KvRead {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    /// The value without the reader's own uncommitted writes. A view that has none returns [`KvRead::get`].
    fn committed_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key)
    }
    /// Whether [`KvRead::get`] of `key` may differ from [`KvRead::committed_get`]. `false` spares the second read.
    fn has_uncommitted(&self, _key: &[u8]) -> bool {
        true
    }
    /// Ascending iteration over keys within the bounds.
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>>;

    /// Visit `(key, value)` pairs in `[lower, upper]` in key order without forcing per-entry
    /// heap allocations. Callback returns `Ok(true)` to continue or `Ok(false)` to stop early.
    fn visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: RangeVisitor<'_>,
    ) -> Result<()> {
        let iter = self.scan(lower, upper)?;
        for pair in iter {
            let (k, v) = pair?;
            if !f(&k, &v)? {
                break;
            }
        }
        Ok(())
    }

    /// Iterate all keys starting with `prefix`.
    fn scan_prefix<'a>(&'a self, prefix: &[u8]) -> Result<KvIter<'a>> {
        match prefix_upper_bound(prefix) {
            Some(end) => {
                let it = self.scan(Bound::Included(prefix), Bound::Excluded(&end))?;
                // `end` is dropped after scan returns; implementations must not borrow bounds.
                Ok(it)
            }
            None => self.scan(Bound::Included(prefix), Bound::Unbounded),
        }
    }

    /// Descending iteration over keys within the bounds (bytewise reverse order).
    ///
    /// The default fallback collects [`KvRead::scan`] and reverses it so minor or test
    /// implementations continue to compile; ordered stores override this with a lazy O(log N)
    /// reverse iterator.
    fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let mut items: Vec<_> = self.scan(lower, upper)?.collect::<Result<Vec<_>>>()?;
        items.reverse();
        Ok(Box::new(items.into_iter().map(Ok)))
    }

    /// Iterate all keys starting with `prefix`, in descending bytewise order.
    fn scan_prefix_rev<'a>(&'a self, prefix: &[u8]) -> Result<KvIter<'a>> {
        match prefix_upper_bound(prefix) {
            Some(end) => {
                let it = self.scan_rev(Bound::Included(prefix), Bound::Excluded(&end))?;
                // `end` is dropped after scan_rev returns; implementations must not borrow bounds.
                Ok(it)
            }
            None => self.scan_rev(Bound::Included(prefix), Bound::Unbounded),
        }
    }
}

/// Write access. Implementations MUST make writes visible to subsequent reads through the same handle.
pub trait KvWrite: KvRead {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
    /// Returns true when a key was present.
    fn delete(&mut self, key: &[u8]) -> Result<bool>;
}

/// Smallest key strictly greater than every key having `prefix` as prefix, or None if unbounded.
pub fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last != 0xff {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// Keyspace prefixes of a branch data tree (see contracts/ARCHITECTURE.md §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaceId(pub u32);

impl SpaceId {
    pub const CATALOG: SpaceId = SpaceId(1);
    pub const SEQUENCES: SpaceId = SpaceId(2);
    pub const BRANCH_META: SpaceId = SpaceId(3);
    /// Large objects: metadata and data pages (layout owned by pgarbor-catalog::large_object).
    pub const LARGE_OBJECTS: SpaceId = SpaceId(4);

    pub fn prefix(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }
    /// Key prefix for a relation's data (`relid >= FIRST_NORMAL_OID`).
    pub fn relation(relid: u32) -> SpaceId {
        SpaceId(relid)
    }
}

/// Simple in-memory KV used by tests and by layers that need a scratch keyspace.
#[derive(Clone, Debug, Default)]
pub struct MemKv {
    pub map: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl KvRead for MemKv {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.map.get(key).cloned())
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let lower = lower.map(|b| b.to_vec());
        let upper = upper.map(|b| b.to_vec());
        Ok(Box::new(
            self.map
                .range::<Vec<u8>, _>((lower, upper))
                .map(|(k, v)| Ok((k.clone(), v.clone()))),
        ))
    }
    fn visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        if bounds_are_empty_ref(lower, upper) {
            return Ok(());
        }
        for (k, v) in self.map.range::<[u8], _>((lower, upper)) {
            if !f(k, v)? {
                break;
            }
        }
        Ok(())
    }
    fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let lower = lower.map(|b| b.to_vec());
        let upper = upper.map(|b| b.to_vec());
        if bounds_are_empty(&lower, &upper) {
            return Ok(Box::new(std::iter::empty()));
        }
        Ok(Box::new(
            self.map
                .range::<Vec<u8>, _>((lower, upper))
                .rev()
                .map(|(k, v)| Ok((k.clone(), v.clone()))),
        ))
    }
}

fn bounds_are_empty_ref(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> bool {
    match (lower, upper) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a > b
                || (a == b
                    && (matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_))))
        }
        _ => false,
    }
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

impl KvWrite for MemKv {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.map.insert(key.to_vec(), value.to_vec());
        Ok(())
    }
    fn delete(&mut self, key: &[u8]) -> Result<bool> {
        Ok(self.map.remove(key).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefix_scan() {
        let mut kv = MemKv::default();
        kv.put(b"a1", b"x").unwrap();
        kv.put(b"a2", b"y").unwrap();
        kv.put(b"b1", b"z").unwrap();
        let keys: Vec<_> = kv.scan_prefix(b"a").unwrap().map(|r| r.unwrap().0).collect();
        assert_eq!(keys, vec![b"a1".to_vec(), b"a2".to_vec()]);
        assert_eq!(prefix_upper_bound(&[0x01, 0xff]), Some(vec![0x02]));
        assert_eq!(prefix_upper_bound(&[0xff]), None);
    }

    #[test]
    fn prefix_scan_rev_and_bounds() {
        let mut kv = MemKv::default();
        kv.put(b"a1", b"1").unwrap();
        kv.put(b"a2", b"2").unwrap();
        kv.put(b"a3", b"3").unwrap();
        kv.put(b"b1", b"4").unwrap();
        let keys: Vec<_> = kv.scan_prefix_rev(b"a").unwrap().map(|r| r.unwrap().0).collect();
        assert_eq!(keys, vec![b"a3".to_vec(), b"a2".to_vec(), b"a1".to_vec()]);
        let keys: Vec<_> = kv.scan_prefix_rev(&[0xff]).unwrap().map(|r| r.unwrap().0).collect();
        assert!(keys.is_empty());

        let probes: [&[u8]; 6] = [b"", b"a0", b"a1", b"a2", b"a3", b"b2"];
        let mut bounds: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        for p in probes {
            bounds.push(Bound::Included(p));
            bounds.push(Bound::Excluded(p));
        }
        for lo in &bounds {
            for hi in &bounds {
                let rev: Vec<_> = kv.scan_rev(*lo, *hi).unwrap().map(|r| r.unwrap()).collect();
                let fwd: Vec<_> = match (lo, hi) {
                    (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b))
                        if a > b || (a == b && (matches!(lo, Bound::Excluded(_)) || matches!(hi, Bound::Excluded(_)))) =>
                    {
                        Vec::new()
                    }
                    _ => {
                        let mut v: Vec<_> = kv.scan(*lo, *hi).unwrap().map(|r| r.unwrap()).collect();
                        v.reverse();
                        v
                    }
                };
                assert_eq!(rev, fwd, "lo={lo:?} hi={hi:?}");
            }
        }
    }

    #[test]
    fn default_scan_rev_fallback_reverses_scan() {
        struct ForwardOnly(MemKv);
        impl KvRead for ForwardOnly {
            fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
                self.0.get(key)
            }
            fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
                self.0.scan(lower, upper)
            }
        }
        let mut inner = MemKv::default();
        inner.put(b"a", b"1").unwrap();
        inner.put(b"b", b"2").unwrap();
        inner.put(b"c", b"3").unwrap();
        let ro = ForwardOnly(inner);
        let got: Vec<_> = ro
            .scan_rev(Bound::Included(&b"a"[..]), Bound::Excluded(&b"c"[..]))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(got, vec![(b"b".to_vec(), b"2".to_vec()), (b"a".to_vec(), b"1".to_vec())]);
        let pref: Vec<_> = ro.scan_prefix_rev(b"b").unwrap().map(|r| r.unwrap().0).collect();
        assert_eq!(pref, vec![b"b".to_vec()]);
    }

    #[test]
    fn visit_range_memkv_and_default_fallback() {
        struct ScanOnly(MemKv);
        impl KvRead for ScanOnly {
            fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
                self.0.get(key)
            }
            fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
                self.0.scan(lower, upper)
            }
        }
        let mut kv = MemKv::default();
        kv.put(b"a", b"1").unwrap();
        kv.put(b"b", b"2").unwrap();
        kv.put(b"c", b"3").unwrap();
        kv.put(b"d", b"4").unwrap();
        let ro = ScanOnly(kv.clone());
        // Empty / inverted bounds return nothing without panicking.
        let mut empty = 0usize;
        kv.visit_range(Bound::Included(&b"c"[..]), Bound::Included(&b"b"[..]), &mut |_, _| {
            empty += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(empty, 0);
        // Both MemKv override and default fallback agree with early stop.
        for store in [&kv as &dyn KvRead, &ro as &dyn KvRead] {
            let mut got = Vec::new();
            store
                .visit_range(Bound::Excluded(&b"a"[..]), Bound::Included(&b"d"[..]), &mut |k, v| {
                    got.push((k.to_vec(), v.to_vec()));
                    Ok(got.len() < 2)
                })
                .unwrap();
            assert_eq!(got, vec![(b"b".to_vec(), b"2".to_vec()), (b"c".to_vec(), b"3".to_vec())]);
        }
    }
}
