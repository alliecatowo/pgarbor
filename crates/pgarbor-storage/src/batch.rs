//! `WriteBatch`: an ordered set of pending puts/deletes (ARCHITECTURE §7 overlay shape).
//! CONTRACT. Fully implemented.
use std::collections::BTreeMap;
use std::ops::Bound;

/// A pre-validated, strictly ascending run of fresh `(key, value)` puts (no duplicates, no deletes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SortedRun {
    /// Variable-length `(key, value)` pairs.
    Pairs(Vec<(Vec<u8>, Vec<u8>)>),
    /// Packed fixed-width entries: consecutive records of `key_len` key bytes followed by
    /// `val_len` value bytes in a single contiguous allocation.
    Fixed { key_len: usize, val_len: usize, bytes: Vec<u8> },
    /// Variable-length entries packed into contiguous byte buffers (zero per-entry allocations).
    Packed {
        /// Key byte offsets (length `n + 1`, starting at 0).
        key_offsets: Vec<u32>,
        /// Value byte offsets (length `n + 1`, starting at 0).
        val_offsets: Vec<u32>,
        keys: Vec<u8>,
        vals: Vec<u8>,
    },
}

impl SortedRun {
    pub fn stride(&self) -> usize {
        match self {
            SortedRun::Pairs(_) | SortedRun::Packed { .. } => 0,
            SortedRun::Fixed { key_len, val_len, .. } => key_len.saturating_add(*val_len),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            SortedRun::Pairs(v) => v.len(),
            SortedRun::Fixed { key_len, val_len, bytes } => {
                let stride = key_len.saturating_add(*val_len);
                if stride == 0 { 0 } else { bytes.len() / stride }
            }
            SortedRun::Packed { key_offsets, .. } => key_offsets.len().saturating_sub(1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bytes_len(&self) -> usize {
        match self {
            SortedRun::Pairs(v) => v.iter().map(|(k, val)| k.len() + val.len()).sum(),
            SortedRun::Fixed { bytes, .. } => bytes.len(),
            SortedRun::Packed { keys, vals, .. } => keys.len() + vals.len(),
        }
    }

    pub fn key_at(&self, i: usize) -> &[u8] {
        match self {
            SortedRun::Pairs(v) => v[i].0.as_slice(),
            SortedRun::Fixed { key_len, val_len, bytes } => {
                let start = i * (key_len + val_len);
                &bytes[start..start + key_len]
            }
            SortedRun::Packed { key_offsets, keys, .. } => {
                &keys[key_offsets[i] as usize..key_offsets[i + 1] as usize]
            }
        }
    }

    pub fn val_at(&self, i: usize) -> &[u8] {
        match self {
            SortedRun::Pairs(v) => v[i].1.as_slice(),
            SortedRun::Fixed { key_len, val_len, bytes } => {
                let start = i * (key_len + val_len) + key_len;
                &bytes[start..start + val_len]
            }
            SortedRun::Packed { val_offsets, vals, .. } => {
                &vals[val_offsets[i] as usize..val_offsets[i + 1] as usize]
            }
        }
    }

    pub fn entry_at(&self, i: usize) -> (&[u8], &[u8]) {
        match self {
            SortedRun::Pairs(v) => (v[i].0.as_slice(), v[i].1.as_slice()),
            SortedRun::Fixed { key_len, val_len, bytes } => {
                let start = i * (key_len + val_len);
                (&bytes[start..start + key_len], &bytes[start + key_len..start + key_len + val_len])
            }
            SortedRun::Packed { key_offsets, val_offsets, keys, vals } => (
                &keys[key_offsets[i] as usize..key_offsets[i + 1] as usize],
                &vals[val_offsets[i] as usize..val_offsets[i + 1] as usize],
            ),
        }
    }

    pub fn first_key(&self) -> Option<&[u8]> {
        (!self.is_empty()).then(|| self.key_at(0))
    }

    pub fn last_key(&self) -> Option<&[u8]> {
        let n = self.len();
        (n > 0).then(|| self.key_at(n - 1))
    }

    /// Verify fixed/packed layout integrity and strict ascending bytewise key order.
    pub fn validate_strictly_ascending(&self) -> bool {
        match self {
            SortedRun::Fixed { key_len, val_len, bytes } => {
                let Some(stride) = key_len.checked_add(*val_len) else {
                    return false;
                };
                if stride == 0 {
                    return bytes.is_empty();
                }
                if !bytes.len().is_multiple_of(stride) {
                    return false;
                }
            }
            SortedRun::Packed { key_offsets, val_offsets, keys, vals } => {
                if key_offsets.len() != val_offsets.len() {
                    return false;
                }
                if key_offsets.is_empty() {
                    return keys.is_empty() && vals.is_empty();
                }
                if key_offsets[0] != 0
                    || val_offsets[0] != 0
                    || *key_offsets.last().unwrap_or(&0) as usize != keys.len()
                    || *val_offsets.last().unwrap_or(&0) as usize != vals.len()
                {
                    return false;
                }
                if key_offsets.windows(2).any(|w| w[0] > w[1])
                    || val_offsets.windows(2).any(|w| w[0] > w[1])
                {
                    return false;
                }
            }
            SortedRun::Pairs(_) => {}
        }
        let n = self.len();
        for i in 1..n {
            if self.key_at(i - 1) >= self.key_at(i) {
                return false;
            }
        }
        true
    }

    pub fn binary_search_key(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        let mut lo = 0usize;
        let mut hi = self.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.key_at(mid).cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    fn partition_point_key(&self, mut pred: impl FnMut(&[u8]) -> bool) -> usize {
        let mut lo = 0usize;
        let mut hi = self.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if pred(self.key_at(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Index range of entries whose keys satisfy `(lower, upper)`.
    pub fn slice_bounds(&self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> std::ops::Range<usize> {
        let n = self.len();
        if n == 0 {
            return 0..0;
        }
        let lo = match lower {
            Bound::Unbounded => 0,
            Bound::Included(b) => self.partition_point_key(|k| k < b),
            Bound::Excluded(b) => self.partition_point_key(|k| k <= b),
        };
        let hi = match upper {
            Bound::Unbounded => n,
            Bound::Included(b) => self.partition_point_key(|k| k <= b),
            Bound::Excluded(b) => self.partition_point_key(|k| k < b),
        };
        if lo >= hi { 0..0 } else { lo..hi }
    }

    /// Remove every entry whose key lies in half-open `[start, end)`. Returns bytes removed.
    pub fn retain_outside(&mut self, start: &[u8], end: &[u8]) -> usize {
        if start >= end || self.is_empty() {
            return 0;
        }
        let range = self.slice_bounds(Bound::Included(start), Bound::Excluded(end));
        if range.is_empty() {
            return 0;
        }
        match self {
            SortedRun::Pairs(v) => {
                let removed_bytes: usize = v[range.clone()].iter().map(|(k, val)| k.len() + val.len()).sum();
                v.drain(range);
                removed_bytes
            }
            SortedRun::Fixed { key_len, val_len, bytes } => {
                let stride = *key_len + *val_len;
                let byte_range = (range.start * stride)..(range.end * stride);
                let removed_bytes = byte_range.len();
                bytes.drain(byte_range);
                removed_bytes
            }
            SortedRun::Packed { key_offsets, val_offsets, keys, vals } => {
                let k_lo = key_offsets[range.start] as usize;
                let k_hi = key_offsets[range.end] as usize;
                let v_lo = val_offsets[range.start] as usize;
                let v_hi = val_offsets[range.end] as usize;
                let k_del = (k_hi - k_lo) as u32;
                let v_del = (v_hi - v_lo) as u32;
                keys.drain(k_lo..k_hi);
                vals.drain(v_lo..v_hi);
                let removed_entries = range.len();
                key_offsets.drain(range.start + 1..=range.end);
                val_offsets.drain(range.start + 1..=range.end);
                for off in &mut key_offsets[range.start + 1..] {
                    *off -= k_del;
                }
                for off in &mut val_offsets[range.start + 1..] {
                    *off -= v_del;
                }
                debug_assert_eq!(key_offsets.len(), val_offsets.len());
                debug_assert!(removed_entries > 0);
                (k_del + v_del) as usize
            }
        }
    }
}

// CONTRACT
/// Ordered pending mutations; later operations on a key replace earlier ones. `None` = delete.
/// Application order in `WriteTxn::apply`: `range_deletes`, then `sorted_runs`, then `ops`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteBatch {
    ops: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    range_deletes: Vec<(Vec<u8>, Vec<u8>)>,
    sorted_runs: Vec<SortedRun>,
}

impl WriteBatch {
    pub fn new() -> WriteBatch {
        WriteBatch::default()
    }
    pub fn from_map(ops: BTreeMap<Vec<u8>, Option<Vec<u8>>>) -> WriteBatch {
        WriteBatch { ops, range_deletes: Vec::new(), sorted_runs: Vec::new() }
    }
    pub fn from_parts(
        ops: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
        range_deletes: Vec<(Vec<u8>, Vec<u8>)>,
        sorted_runs: Vec<SortedRun>,
    ) -> WriteBatch {
        WriteBatch { ops, range_deletes, sorted_runs }
    }
    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        self.ops.insert(key.to_vec(), Some(value.to_vec()));
    }
    pub fn delete(&mut self, key: &[u8]) {
        self.ops.insert(key.to_vec(), None);
    }
    /// Record a half-open `[start, end)` range deletion (applied before `sorted_runs` and `ops`).
    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) {
        if start < end {
            self.range_deletes.push((start.to_vec(), end.to_vec()));
        }
    }
    pub fn push_range_delete(&mut self, start: Vec<u8>, end: Vec<u8>) {
        if start < end {
            self.range_deletes.push((start, end));
        }
    }
    pub fn range_deletes(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.range_deletes
    }
    pub fn push_sorted_run(&mut self, run: SortedRun) {
        if !run.is_empty() {
            self.sorted_runs.push(run);
        }
    }
    pub fn sorted_runs(&self) -> &[SortedRun] {
        &self.sorted_runs
    }
    /// `None` = key not in batch; `Some(None)` = deleted in batch; `Some(Some(v))` = put.
    pub fn get(&self, key: &[u8]) -> Option<Option<&[u8]>> {
        if let Some(v) = self.ops.get(key) {
            return Some(v.as_deref());
        }
        for run in self.sorted_runs.iter().rev() {
            if run.first_key().is_some_and(|f| key >= f)
                && run.last_key().is_some_and(|l| key <= l)
                && let Ok(i) = run.binary_search_key(key)
            {
                return Some(Some(run.val_at(i)));
            }
        }
        if self.range_deletes.iter().any(|(s, e)| key >= s.as_slice() && key < e.as_slice()) {
            return Some(None);
        }
        None
    }
    pub fn len(&self) -> usize {
        self.ops.len() + self.sorted_runs.iter().map(SortedRun::len).sum::<usize>()
    }
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty() && self.range_deletes.is_empty() && self.sorted_runs.is_empty()
    }
    pub fn has_deletes(&self) -> bool {
        !self.range_deletes.is_empty() || self.ops.values().any(|v| v.is_none())
    }
    /// `true` when the batch is non-empty and every operation is a delete.
    pub fn is_all_deletes(&self) -> bool {
        self.sorted_runs.is_empty() && !self.ops.is_empty() && self.ops.values().all(|v| v.is_none())
    }
    /// Add many delete keys to the batch (coalescing duplicates via the ordered map).
    pub fn delete_many(&mut self, keys: impl IntoIterator<Item = Vec<u8>>) {
        for key in keys {
            self.ops.insert(key, None);
        }
    }
    /// Build a delete-only batch from keys (sorted and coalesced into the ordered map).
    pub fn from_deletes(keys: impl IntoIterator<Item = Vec<u8>>) -> WriteBatch {
        let mut ops = BTreeMap::new();
        for key in keys {
            ops.insert(key, None);
        }
        WriteBatch { ops, range_deletes: Vec::new(), sorted_runs: Vec::new() }
    }
    /// Sort and deduplicate a slice of delete keys in place so batched B+tree deletion visits
    /// each affected leaf and subtree at most once.
    pub fn coalesce_sorted_keys(keys: &mut Vec<Vec<u8>>) {
        keys.sort_unstable();
        keys.dedup();
    }
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], Option<&[u8]>)> {
        self.ops.iter().map(|(k, v)| (k.as_slice(), v.as_deref()))
    }
    pub fn range<'a>(
        &'a self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)> + 'a {
        let lower = lower.map(|b| b.to_vec());
        let upper = upper.map(|b| b.to_vec());
        let empty = match (&lower, &upper) {
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
                a > b || (a == b && (matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_))))
            }
            _ => false,
        };
        let it = if empty { None } else { Some(self.ops.range::<Vec<u8>, _>((lower, upper))) };
        it.into_iter().flatten().map(|(k, v)| (k.as_slice(), v.as_deref()))
    }
    pub fn clear(&mut self) {
        self.ops.clear();
        self.range_deletes.clear();
        self.sorted_runs.clear();
    }
    pub fn as_map(&self) -> &BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        &self.ops
    }
    pub fn into_map(self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        self.ops
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn last_write_wins_and_empty_range_is_safe() {
        let mut b = WriteBatch::new();
        b.put(b"a", b"1");
        b.delete(b"a");
        b.put(b"b", b"2");
        assert_eq!(b.get(b"a"), Some(None));
        assert_eq!(b.range(Bound::Included(b"z"), Bound::Included(b"a")).count(), 0);
        assert_eq!(b.range(Bound::Included(b"a"), Bound::Excluded(b"a")).count(), 0);
        assert_eq!(b.range(Bound::Unbounded, Bound::Unbounded).count(), 2);
    }

    #[test]
    fn range_deletes_and_sorted_runs_precedence_and_emptiness() {
        let mut b = WriteBatch::new();
        assert!(b.is_empty());
        b.delete_range(b"a", b"m");
        assert!(!b.is_empty());
        assert!(b.has_deletes());
        assert!(!b.is_all_deletes());
        assert_eq!(b.get(b"b"), Some(None));
        assert_eq!(b.get(b"m"), None);

        let mut run = SortedRun::Fixed {
            key_len: 2,
            val_len: 1,
            bytes: b"ab1ac2ad3".to_vec(),
        };
        assert!(run.validate_strictly_ascending());
        assert_eq!(run.retain_outside(b"ac", b"ad"), 3);
        assert_eq!(run.len(), 2);
        assert_eq!(run.entry_at(0), (&b"ab"[..], &b"1"[..]));
        assert_eq!(run.entry_at(1), (&b"ad"[..], &b"3"[..]));
        b.push_sorted_run(run);
        assert_eq!(b.len(), 2);
        assert_eq!(b.get(b"ab"), Some(Some(&b"1"[..])));
        b.put(b"ab", b"9");
        assert_eq!(b.get(b"ab"), Some(Some(&b"9"[..])));
        b.clear();
        assert!(b.is_empty());
    }
}
