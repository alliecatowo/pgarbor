//! Set of heap rows an index search found: sorted, disjoint rowid ranges.
//!
//! A [`Span`] without `recheck` holds only rows that match the search. A span with `recheck` may hold
//! rows that do not match, and rowids that have no row at all, so the reader evaluates the original
//! condition on every row of it (PostgreSQL's lossy bitmap pages play the same role).

/// Rowids `lo..=hi`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub lo: u64,
    pub hi: u64,
    pub recheck: bool,
}

/// Rows found by an index search (module docs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bitmap {
    spans: Vec<Span>,
}

impl Bitmap {
    /// From rowids in ascending order (repeats allowed).
    pub fn from_sorted(rowids: impl IntoIterator<Item = u64>, recheck: bool) -> Bitmap {
        let mut out = Bitmap::default();
        for id in rowids {
            out.push(Span { lo: id, hi: id, recheck });
        }
        out
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Retain at most the first `max_rows` rowids across spans, preserving `recheck` flags and
    /// sorted, disjoint invariants.
    pub fn truncate_rows(&mut self, max_rows: usize) {
        if max_rows == 0 {
            self.spans.clear();
            return;
        }
        let mut remaining = u64::try_from(max_rows).unwrap_or(u64::MAX);
        let mut keep = 0usize;
        for span in &mut self.spans {
            if remaining == 0 {
                break;
            }
            let diff = span.hi.saturating_sub(span.lo);
            if diff < remaining {
                remaining -= diff + 1;
                keep += 1;
            } else {
                span.hi = span.lo + (remaining - 1);
                keep += 1;
                break;
            }
        }
        self.spans.truncate(keep);
    }

    /// Append a span that starts at or after the start of the last one. Overlap with the last span is
    /// trimmed, adjacent spans of the same kind are joined.
    pub fn push(&mut self, mut s: Span) {
        if let Some(last) = self.spans.last_mut() {
            if s.lo <= last.hi {
                if s.hi <= last.hi {
                    return;
                }
                s.lo = last.hi + 1;
            }
            if last.recheck == s.recheck && last.hi.checked_add(1) == Some(s.lo) {
                last.hi = s.hi;
                return;
            }
        }
        if s.lo <= s.hi {
            self.spans.push(s);
        }
    }

    /// Rows in both sets. A row needs a recheck when either side asks for one.
    pub fn intersect(&self, other: &Bitmap) -> Bitmap {
        let mut out = Bitmap::default();
        let (mut i, mut j) = (0, 0);
        while let (Some(a), Some(b)) = (self.spans.get(i), other.spans.get(j)) {
            let (lo, hi) = (a.lo.max(b.lo), a.hi.min(b.hi));
            if lo <= hi {
                out.push(Span { lo, hi, recheck: a.recheck || b.recheck });
            }
            if a.hi <= b.hi {
                i += 1;
            } else {
                j += 1;
            }
        }
        out
    }

    /// Rows in either set. A row needs a recheck only when no side has it without one.
    pub fn union(&self, other: &Bitmap) -> Bitmap {
        // Every point where membership can change, then one pass over the pieces between them.
        let all = || self.spans.iter().chain(other.spans.iter());
        let mut cuts: Vec<u64> = all().flat_map(|s| [Some(s.lo), s.hi.checked_add(1)]).flatten().collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut out = Bitmap::default();
        let (mut i, mut j) = (0, 0);
        for (n, &lo) in cuts.iter().enumerate() {
            let hi = cuts.get(n + 1).map_or(u64::MAX, |next| next - 1);
            let a = covering(&self.spans, &mut i, lo);
            let b = covering(&other.spans, &mut j, lo);
            let recheck = match (a, b) {
                (None, None) => continue,
                (Some(r), None) | (None, Some(r)) => r,
                (Some(x), Some(y)) => x && y,
            };
            out.push(Span { lo, hi, recheck });
        }
        out
    }
}

/// `recheck` of the span that holds `at`; `pos` moves forward past spans that end before it.
fn covering(spans: &[Span], pos: &mut usize, at: u64) -> Option<bool> {
    while spans.get(*pos).is_some_and(|s| s.hi < at) {
        *pos += 1;
    }
    spans.get(*pos).filter(|s| s.lo <= at).map(|s| s.recheck)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(lo: u64, hi: u64, recheck: bool) -> Span {
        Span { lo, hi, recheck }
    }
    fn bm(spans: &[Span]) -> Bitmap {
        Bitmap { spans: spans.to_vec() }
    }

    #[test]
    fn neighbours_join_and_repeats_vanish() {
        assert_eq!(Bitmap::from_sorted([1, 2, 2, 3, 7], false).spans(), &[s(1, 3, false), s(7, 7, false)]);
        let mut b = bm(&[s(1, 5, true)]);
        b.push(s(4, 9, false));
        assert_eq!(b.spans(), &[s(1, 5, true), s(6, 9, false)]);
    }

    #[test]
    fn set_operations_agree_with_a_row_by_row_model() {
        let a = bm(&[s(1, 4, false), s(6, 9, true), s(20, u64::MAX, true)]);
        let b = bm(&[s(3, 7, true), s(9, 12, false), s(30, 30, false)]);
        let at = |m: &Bitmap, id: u64| m.spans().iter().find(|s| s.lo <= id && id <= s.hi).map(|s| s.recheck);
        let (and, or) = (a.intersect(&b), a.union(&b));
        for id in (0..40).chain([u64::MAX - 1, u64::MAX]) {
            let (x, y) = (at(&a, id), at(&b, id));
            assert_eq!(at(&and, id), x.zip(y).map(|(x, y)| x || y), "and {id}");
            let want = match (x, y) {
                (Some(x), Some(y)) => Some(x && y),
                (x, y) => x.or(y),
            };
            assert_eq!(at(&or, id), want, "or {id}");
        }
        for m in [&and, &or] {
            assert!(m.spans().windows(2).all(|w| w[0].hi < w[1].lo));
        }
        assert!(Bitmap::default().union(&Bitmap::default()).is_empty());
    }

    #[test]
    fn truncate_rows_handles_boundaries_recheck_and_u64_max() {
        let base = bm(&[s(1, 3, false), s(10, 12, true), s(20, 25, false)]);

        let mut zero = base.clone();
        zero.truncate_rows(0);
        assert!(zero.is_empty());

        let mut empty = Bitmap::default();
        empty.truncate_rows(5);
        assert!(empty.is_empty());

        let mut exact = base.clone();
        exact.truncate_rows(3);
        assert_eq!(exact.spans(), &[s(1, 3, false)]);

        let mut partial = base.clone();
        partial.truncate_rows(5);
        assert_eq!(partial.spans(), &[s(1, 3, false), s(10, 11, true)]);
        assert!(partial.spans().windows(2).all(|w| w[0].hi < w[1].lo));

        let mut all = base.clone();
        all.truncate_rows(12);
        assert_eq!(all, base);
        let mut over = base.clone();
        over.truncate_rows(100);
        assert_eq!(over, base);

        let mut full = bm(&[s(0, u64::MAX, true)]);
        full.truncate_rows(1);
        assert_eq!(full.spans(), &[s(0, 0, true)]);

        let mut wide = bm(&[s(0, u64::MAX, true)]);
        wide.truncate_rows(usize::MAX);
        assert_eq!(wide.spans(), &[s(0, u64::MAX - 1, true)]);

        let mut top = bm(&[s(u64::MAX, u64::MAX, false)]);
        top.truncate_rows(1);
        assert_eq!(top.spans(), &[s(u64::MAX, u64::MAX, false)]);
    }
}
