//! Cluster-wide ("shared catalog") rows.
//!
//! Every database of a branch has its own tree, except that roles, memberships, databases, their
//! comments and `cat:shared_version` live only in the tree of the database with OID 5. A transaction
//! on another database keeps one overlay and routes each key to the tree that owns it.

use pgarbor_branches::POSTGRES_DATABASE_OID;
pub use pgarbor_common::shared_keys::{is_shared_key, shared_version_key};
use pgarbor_common::shared_keys::{DESCRIPTION_KIND, SHARED_CLASSES, SHARED_KINDS};
use pgarbor_common::{KvIter, KvRead, Oid, Result, SpaceId};
use pgarbor_storage::TreeSnapshot;
use std::iter::Peekable;
use std::ops::Bound;

/// The database whose tree holds the shared rows.
pub const SHARED_DATABASE_OID: Oid = POSTGRES_DATABASE_OID;

/// The disjoint ranges `[low, high)` that hold exactly the shared keys, in key order.
fn shared_ranges() -> Vec<(Vec<u8>, Vec<u8>)> {
    let catalog = SpaceId::CATALOG.prefix();
    let mut out = Vec::with_capacity(SHARED_CLASSES.len() + SHARED_KINDS.len() + 1);
    let mut push = |prefix: Vec<u8>| {
        let mut high = prefix.clone();
        // No prefix used here ends in 0xff.
        if let Some(last) = high.last_mut() {
            *last = last.saturating_add(1);
        }
        out.push((prefix, high));
    };
    for class in SHARED_CLASSES {
        let mut p = catalog.to_vec();
        p.push(DESCRIPTION_KIND);
        p.extend_from_slice(&class.to_be_bytes());
        push(p);
    }
    for kind in SHARED_KINDS {
        let mut p = catalog.to_vec();
        p.push(kind);
        push(p);
    }
    // Exactly one key: [key, key ++ 00).
    let version = shared_version_key();
    let mut high = version.clone();
    high.push(0);
    out.push((version, high));
    out
}

/// `[lower, upper)`-style intersection of the caller's bounds with `[low, high)`; None when empty.
type BoundPair<'k> = (Bound<&'k [u8]>, Bound<&'k [u8]>);

pub(crate) fn clip<'k>(
    lower: Bound<&'k [u8]>,
    upper: Bound<&'k [u8]>,
    low: &'k [u8],
    high: &'k [u8],
) -> Option<BoundPair<'k>> {
    let lower = match lower {
        Bound::Included(k) | Bound::Excluded(k) if k >= low => lower,
        _ => Bound::Included(low),
    };
    let upper = match upper {
        Bound::Included(k) | Bound::Excluded(k) if k < high => upper,
        _ => Bound::Excluded(high),
    };
    let (a, a_inclusive) = match lower {
        Bound::Included(k) => (k, true),
        Bound::Excluded(k) => (k, false),
        Bound::Unbounded => (low, true),
    };
    let (b, b_inclusive) = match upper {
        Bound::Included(k) => (k, true),
        Bound::Excluded(k) => (k, false),
        Bound::Unbounded => (high, false),
    };
    (a < b || (a == b && a_inclusive && b_inclusive)).then_some((lower, upper))
}

/// Ordered scan of one database's view: the non-shared keys of `local` merged with the shared keys
/// of `shared`.
pub(crate) fn scan<'a>(
    local: &'a TreeSnapshot,
    shared: &'a TreeSnapshot,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> Result<KvIter<'a>> {
    let local = local.scan(lower, upper)?.filter(|r| !matches!(r, Ok((k, _)) if is_shared_key(k)));
    let mut parts: Vec<KvIter<'a>> = Vec::new();
    for (low, high) in shared_ranges() {
        if let Some((lo, hi)) = clip(lower, upper, &low, &high) {
            parts.push(shared.scan(lo, hi)?);
        }
    }
    let local: KvIter<'a> = Box::new(local);
    let shared: KvIter<'a> = Box::new(parts.into_iter().flatten());
    Ok(Box::new(Union { a: local.peekable(), b: shared.peekable() }))
}

/// Descending ordered scan of one database's view: the non-shared keys of `local` merged with the
/// shared keys of `shared`.
pub(crate) fn scan_rev<'a>(
    local: &'a TreeSnapshot,
    shared: &'a TreeSnapshot,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> Result<KvIter<'a>> {
    let local = local.scan_rev(lower, upper)?.filter(|r| !matches!(r, Ok((k, _)) if is_shared_key(k)));
    let mut parts: Vec<KvIter<'a>> = Vec::new();
    for (low, high) in shared_ranges().into_iter().rev() {
        if let Some((lo, hi)) = clip(lower, upper, &low, &high) {
            parts.push(shared.scan_rev(lo, hi)?);
        }
    }
    let local: KvIter<'a> = Box::new(local);
    let shared: KvIter<'a> = Box::new(parts.into_iter().flatten());
    Ok(Box::new(UnionRev { a: local.peekable(), b: shared.peekable() }))
}

/// Ordered union of two scans with disjoint keys.
struct Union<'a> {
    a: Peekable<KvIter<'a>>,
    b: Peekable<KvIter<'a>>,
}

impl Iterator for Union<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let take_a = match (self.a.peek(), self.b.peek()) {
            (Some(Ok((a, _))), Some(Ok((b, _)))) => a < b,
            (Some(Err(_)), _) => true,
            (_, Some(Err(_))) => false,
            (a, _) => a.is_some(),
        };
        if take_a { self.a.next() } else { self.b.next() }
    }
}

/// Descending ordered union of two scans with disjoint keys.
struct UnionRev<'a> {
    a: Peekable<KvIter<'a>>,
    b: Peekable<KvIter<'a>>,
}

impl Iterator for UnionRev<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let take_a = match (self.a.peek(), self.b.peek()) {
            (Some(Ok((a, _))), Some(Ok((b, _)))) => a > b,
            (Some(Err(_)), _) => true,
            (_, Some(Err(_))) => false,
            (a, _) => a.is_some(),
        };
        if take_a { self.a.next() } else { self.b.next() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_sorted_and_cover_the_predicate() {
        let ranges = shared_ranges();
        assert!(ranges.windows(2).all(|w| w[0].1 <= w[1].0));
        assert!(ranges.iter().all(|(low, _)| is_shared_key(low) || low.len() == 5 || low[4] == b'D'));
        assert!(!is_shared_key(&[0, 0, 0, 1, b'r', 0, 0, 0, 1]));
        assert!(is_shared_key(&[0, 0, 0, 1, b'a', 0, 0, 0, 1]));
        assert!(is_shared_key(&[0, 0, 0, 1, b'D', 0, 0, 4, 0xec]));
        assert!(!is_shared_key(&[0, 0, 0, 1, b'D', 0, 0, 4, 0xeb]));
    }
}
