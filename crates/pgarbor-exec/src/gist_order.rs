//! The order in which a GiST index over points returns its rows, for CLUSTER.
//!
//! PostgreSQL builds such an index from the points in Z-order. It collects up to four pages of them, lets
//! the picksplit method of the operator class cut these into pages that fit, and does the same with the
//! entries of the pages one level up. A scan without conditions keeps the pages it still has to read
//! in a pairing heap, in which all are equal, so that the shape of the heap decides who is next.
//!
//! This follows both step by step. It gives the order of an index that is built over the rows as they are;
//! rows inserted later get their place in PostgreSQL by penalty and, between equals, by chance.
use std::cmp::Ordering;

use pgarbor_common::Result;
use pgarbor_types::physical::{max_align, LINE_POINTER, PAGE_HEADER, PAGE_SIZE};

/// Bytes for entries on a page: the page ends with 16 bytes of the access method.
const CAPACITY: usize = PAGE_SIZE - PAGE_HEADER - 16;
/// Pages collected before they are cut.
const COLLECTED: usize = 4;
/// Each side of a cut has more than this share of the entries.
const LIMIT_RATIO: f64 = 0.3;

/// PostgreSQL's order of floating point numbers: NaN equals itself and is above everything.
fn order(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

fn lesser(a: f64, b: f64) -> f64 {
    if order(b, a).is_lt() { b } else { a }
}

fn greater(a: f64, b: f64) -> f64 {
    if order(b, a).is_gt() { b } else { a }
}

/// The key the points are sorted by. Interleave the bits of the two coordinates, each cut to `float4` and mapped to an integer that orders
/// as the number does (NaN above everything).
pub(crate) fn z_order(x: f64, y: f64) -> u64 {
    fn ordered(v: f64) -> u64 {
        let f = v as f32;
        let bits = f.to_bits();
        u64::from(if f.is_nan() {
            u32::MAX
        } else if bits & 0x8000_0000 != 0 {
            !bits
        } else {
            bits | 0x8000_0000
        })
    }
    let spread = |mut v: u64| {
        for (shift, mask) in [
            (16, 0x0000_FFFF_0000_FFFF),
            (8, 0x00FF_00FF_00FF_00FF),
            (4, 0x0F0F_0F0F_0F0F_0F0F),
            (2, 0x3333_3333_3333_3333),
            (1, 0x5555_5555_5555_5555),
        ] {
            v = (v | (v << shift)) & mask;
        }
        v
    };
    spread(ordered(x)) | (spread(ordered(y)) << 1)
}

/// Smallest box around some points; the first index is the dimension.
#[derive(Clone, Copy)]
struct Bounds {
    low: [f64; 2],
    high: [f64; 2],
}

impl Bounds {
    fn with(self, other: Bounds) -> Bounds {
        let each = |f: fn(f64, f64) -> f64, a: [f64; 2], b: [f64; 2]| [f(a[0], b[0]), f(a[1], b[1])];
        Bounds { low: each(lesser, self.low, other.low), high: each(greater, self.high, other.high) }
    }

    fn area(&self) -> f64 {
        if (0..2).any(|d| order(self.high[d], self.low[d]).is_le()) {
            0.0
        } else if self.high.iter().any(|v| v.is_nan()) {
            f64::INFINITY
        } else {
            (self.high[0] - self.low[0]) * (self.high[1] - self.low[1])
        }
    }

    /// How much this box grows to include `other`.
    fn penalty(&self, other: Bounds) -> f64 {
        self.with(other).area() - self.area()
    }
}

/// An entry: its key (`None` for NULL) and the row or page it stands for.
#[derive(Clone, Copy)]
struct Entry {
    key: Option<Bounds>,
    item: usize,
}

impl Entry {
    /// Bytes on the page, with the line pointer. A NULL has a bitmap instead of a box.
    fn space(&self) -> usize {
        const HEADER: usize = 8;
        max_align(HEADER + if self.key.is_some() { 32 } else { 4 }) + LINE_POINTER
    }
}

fn bounds(entries: &[Entry]) -> Option<Bounds> {
    entries.iter().filter_map(|e| e.key).reduce(Bounds::with)
}

/// The place where a dimension is cut.
struct Cut {
    dim: usize,
    /// Lowest value of the right side and highest of the left.
    right_low: f64,
    left_high: f64,
    overlap: f32,
    ratio: f32,
    range: f64,
}

struct Cuts {
    count: usize,
    around: Bounds,
    best: Option<Cut>,
}

impl Cuts {
    /// Compare a cut with the best so far. `least` and `most`: entries on the left side at least and at most.
    fn consider(&mut self, dim: usize, right_low: f64, least: usize, left_high: f64, most: usize) {
        let left = if least >= self.count.div_ceil(2) { least } else { most.min(self.count / 2) };
        let ratio = left.min(self.count - left) as f32 / self.count as f32;
        if f64::from(ratio) <= LIMIT_RATIO {
            return;
        }
        let range = self.around.high[dim] - self.around.low[dim];
        let overlap = ((left_high - right_low) / range) as f32;
        let positive = |v: f32| if v >= 0.0 { v } else { 0.0 };
        let better = match &self.best {
            None => true,
            Some(b) if b.dim == dim => overlap < b.overlap || overlap == b.overlap && ratio > b.ratio,
            // Between dimensions a gap is as good as another, and the wider range wins.
            Some(b) => {
                let (new, old) = (positive(overlap), positive(b.overlap));
                new < old || range > b.range && new <= old
            }
        };
        if better {
            self.best = Some(Cut { dim, right_low, left_high, overlap, ratio, range });
        }
    }

    /// Consider every cut between the intervals of one dimension.
    fn consider_dimension(&mut self, dim: usize, keys: &[Bounds]) {
        let mut by_low: Vec<(f64, f64)> = keys.iter().map(|k| (k.low[dim], k.high[dim])).collect();
        let mut by_high = by_low.clone();
        by_low.sort_by(|a, b| order(a.0, b.0));
        by_high.sort_by(|a, b| order(a.1, b.1));
        let n = keys.len();
        // The lowest end of the left side for each start of the right side ...
        let (mut i, mut inside) = (0, 0);
        let (mut right_low, mut left_high) = (by_low[0].0, by_high[0].0);
        loop {
            while i < n && order(right_low, by_low[i].0).is_eq() {
                left_high = greater(left_high, by_low[i].1);
                i += 1;
            }
            if i >= n {
                break;
            }
            right_low = by_low[i].0;
            while inside < n && order(by_high[inside].1, left_high).is_le() {
                inside += 1;
            }
            self.consider(dim, right_low, i, left_high, inside);
        }
        // ... and the highest start of the right side for each end of the left side.
        let (mut i, mut outside) = (n, n);
        let (mut right_low, mut left_high) = (by_low[n - 1].1, by_high[n - 1].1);
        loop {
            while i > 0 && order(left_high, by_high[i - 1].1).is_eq() {
                right_low = lesser(right_low, by_high[i - 1].0);
                i -= 1;
            }
            if i == 0 {
                break;
            }
            left_high = by_high[i - 1].1;
            while outside > 0 && order(by_low[outside - 1].0, right_low).is_ge() {
                outside -= 1;
            }
            self.consider(dim, right_low, outside, left_high, i);
        }
    }
}

/// One side of a cut.
#[derive(Default)]
struct Side {
    members: Vec<usize>,
    around: Option<Bounds>,
}

impl Side {
    fn place(&mut self, member: usize, key: Bounds) {
        self.members.push(member);
        self.around = Some(self.around.map_or(key, |a| a.with(key)));
    }

    fn penalty(&self, key: Bounds) -> f64 {
        self.around.map_or(0.0, |a| a.penalty(key))
    }
}

/// Cut a set of boxes in two (`box_ops` picksplit). Returns the positions on each side.
fn cut_boxes(keys: &[Bounds], around: Bounds) -> (Vec<usize>, Vec<usize>) {
    let n = keys.len();
    let mut cuts = Cuts { count: n, around, best: None };
    for dim in 0..2 {
        cuts.consider_dimension(dim, keys);
    }
    let Some(cut) = cuts.best else { return ((0..n / 2).collect(), (n / 2..n).collect()) };
    let (mut left, mut right, mut either) = (Side::default(), Side::default(), Vec::new());
    for (i, key) in keys.iter().enumerate() {
        if order(key.high[cut.dim], cut.left_high).is_gt() {
            right.place(i, *key);
        } else if order(key.low[cut.dim], cut.right_low).is_ge() {
            either.push(i);
        } else {
            left.place(i, *key);
        }
    }
    // Boxes that fit on both sides go where they add less, those with the smallest difference first.
    let least = (LIMIT_RATIO * n as f64).ceil() as usize;
    let mut either: Vec<(f64, usize)> =
        either.into_iter().map(|i| ((left.penalty(keys[i]) - right.penalty(keys[i])).abs(), i)).collect();
    sort(&mut either);
    let count = either.len();
    for (done, (_, i)) in either.into_iter().enumerate() {
        let rest = count - done;
        let to_left = if left.members.len() + rest <= least {
            true
        } else if right.members.len() + rest <= least {
            false
        } else {
            left.penalty(keys[i]) < right.penalty(keys[i])
        };
        let side = if to_left { &mut left } else { &mut right };
        side.place(i, keys[i]);
    }
    (left.members, right.members)
}

/// PostgreSQL's quicksort (Bentley and McIlroy), whose order of equal elements shows in the result.
fn sort(mut v: &mut [(f64, usize)]) {
    fn cmp(v: &[(f64, usize)], a: usize, b: usize) -> Ordering {
        order(v[a].0, v[b].0)
    }
    fn median(v: &[(f64, usize)], a: usize, b: usize, c: usize) -> usize {
        match (cmp(v, a, b).is_lt(), cmp(v, b, c), cmp(v, a, c).is_lt()) {
            (true, Ordering::Less, _) | (false, Ordering::Greater, _) => b,
            (true, _, true) | (false, _, false) => c,
            _ => a,
        }
    }
    loop {
        let n = v.len();
        if n < 7 {
            for i in 1..n {
                let mut at = i;
                while at > 0 && cmp(v, at - 1, at).is_gt() {
                    v.swap(at - 1, at);
                    at -= 1;
                }
            }
            return;
        }
        if (1..n).all(|i| cmp(v, i - 1, i).is_le()) {
            return;
        }
        let mut middle = n / 2;
        if n > 7 {
            let (mut first, mut last) = (0, n - 1);
            if n > 40 {
                let d = n / 8;
                first = median(v, 0, d, 2 * d);
                middle = median(v, middle - d, middle, middle + d);
                last = median(v, last - 2 * d, last - d, last);
            }
            middle = median(v, first, middle, last);
        }
        v.swap(0, middle);
        // Elements equal to the pivot gather at both ends: `0..low_equal` and `high_equal..n`; `low..high` is
        // still to be looked at.
        let (mut low_equal, mut low, mut high, mut high_equal) = (1, 1, n, n);
        loop {
            while low < high && cmp(v, low, 0).is_le() {
                if cmp(v, low, 0).is_eq() {
                    v.swap(low_equal, low);
                    low_equal += 1;
                }
                low += 1;
            }
            while low < high && cmp(v, high - 1, 0).is_ge() {
                if cmp(v, high - 1, 0).is_eq() {
                    high_equal -= 1;
                    v.swap(high - 1, high_equal);
                }
                high -= 1;
            }
            if low >= high {
                break;
            }
            v.swap(low, high - 1);
            low += 1;
            high -= 1;
        }
        let moved = low_equal.min(low - low_equal);
        for i in 0..moved {
            v.swap(i, low - moved + i);
        }
        let moved = (high_equal - high).min(n - high_equal);
        for i in 0..moved {
            v.swap(low + i, n - moved + i);
        }
        let (below, above) = (low - low_equal, high_equal - high);
        let (left, right) = v.split_at_mut(n - above);
        let left = &mut left[..below];
        let (first, then) = if below <= above { (left, right) } else { (right, left) };
        sort(first);
        v = then;
    }
}

/// Cut entries into pages that fit (`gistSplit`).
fn split(entries: Vec<Entry>, out: &mut Vec<Vec<Entry>>) {
    // Pages still to be cut, the next one last.
    let mut todo = vec![entries];
    let mut whole = true;
    while let Some(entries) = todo.pop() {
        if !whole && entries.iter().map(Entry::space).sum::<usize>() <= CAPACITY || entries.len() < 2 {
            out.push(entries);
            continue;
        }
        whole = false;
        let keys: Vec<Bounds> = entries.iter().filter_map(|e| e.key).collect();
        let (left, right): (Vec<Entry>, Vec<Entry>) = match bounds(&entries) {
            // Only NULLs.
            None => {
                let half = (entries.len() / 2).saturating_sub(1);
                (entries[half..].to_vec(), entries[..half].to_vec())
            }
            Some(_) if keys.len() < entries.len() => entries.into_iter().partition(|e| e.key.is_some()),
            Some(around) => {
                let (left, right) = cut_boxes(&keys, around);
                let take = |side: Vec<usize>| side.into_iter().map(|i| entries[i]).collect();
                (take(left), take(right))
            }
        };
        todo.push(right);
        todo.push(left);
    }
}

/// A finished page: rows of a leaf, or pages below.
struct Page {
    leaf: bool,
    items: Vec<usize>,
}

/// The pages of one level that are not finished.
struct Level {
    pages: Vec<Vec<Entry>>,
    /// Bytes on the last one.
    used: usize,
}

#[derive(Default)]
struct Build {
    levels: Vec<Level>,
    finished: Vec<Page>,
}

impl Build {
    fn add(&mut self, level: usize, entry: Entry, check: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        if self.levels.len() == level {
            self.levels.push(Level { pages: vec![Vec::new()], used: 0 });
        }
        if self.levels[level].used + entry.space() > CAPACITY - LINE_POINTER {
            if self.levels[level].pages.len() == COLLECTED {
                self.flush(level, check)?;
            } else {
                self.levels[level].pages.push(Vec::new());
                self.levels[level].used = 0;
            }
        }
        let l = &mut self.levels[level];
        l.used += entry.space();
        if let Some(page) = l.pages.last_mut() {
            page.push(entry);
        }
        Ok(())
    }

    /// Cut the collected pages of a level anew and give their entries to the level above.
    fn flush(&mut self, level: usize, check: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        check()?;
        let mut collected = std::mem::replace(&mut self.levels[level], Level { pages: vec![Vec::new()], used: 0 }).pages;
        let mut pages = Vec::new();
        if collected.len() == 1 {
            pages.append(&mut collected);
        } else {
            split(collected.concat(), &mut pages);
        }
        for page in pages {
            let entry = Entry { key: bounds(&page), item: self.finished.len() };
            self.finished.push(Page { leaf: level == 0, items: page.into_iter().map(|e| e.item).collect() });
            self.add(level + 1, entry, check)?;
        }
        Ok(())
    }
}

/// A page to be read, in a pairing heap of equals. The first child is the last of the list.
struct Waiting {
    page: usize,
    children: Vec<Waiting>,
}

fn merge(heap: Option<Waiting>, other: Waiting) -> Waiting {
    match heap {
        None => other,
        Some(mut root) => {
            root.children.push(other);
            root
        }
    }
}

/// The heap without its root.
fn without_root(children: Vec<Waiting>) -> Option<Waiting> {
    let mut rest = children.into_iter().rev();
    let mut pairs = Vec::new();
    while let Some(mut first) = rest.next() {
        first.children.extend(rest.next());
        pairs.push(first);
    }
    pairs.into_iter().rev().fold(None, |heap, pair| Some(merge(heap, pair)))
}

/// `points`: the keys in the order they are sorted for the build. Returns their positions in the order of a
/// scan of the index. `check` looks for interrupts.
pub(crate) fn scan_order(points: &[Option<(f64, f64)>], check: &mut dyn FnMut() -> Result<()>) -> Result<Vec<usize>> {
    let mut build = Build::default();
    for (item, point) in points.iter().enumerate() {
        let key = point.map(|(x, y)| Bounds { low: [x, y], high: [x, y] });
        build.add(0, Entry { key, item }, check)?;
    }
    let mut top = 0;
    while top + 1 < build.levels.len() || build.levels.get(top).is_some_and(|l| l.pages.len() > 1) {
        build.flush(top, check)?;
        top += 1;
    }
    let Some(root) = build.levels.pop().and_then(|mut l| l.pages.pop()) else { return Ok(Vec::new()) };
    build.finished.push(Page { leaf: top == 0, items: root.into_iter().map(|e| e.item).collect() });

    let mut found = Vec::with_capacity(points.len());
    let mut heap = Some(Waiting { page: build.finished.len() - 1, children: Vec::new() });
    while let Some(next) = heap {
        heap = without_root(next.children);
        let Some(page) = build.finished.get(next.page) else { continue };
        if page.leaf {
            found.extend_from_slice(&page.items);
        } else {
            check()?;
            for below in &page.items {
                heap = Some(merge(heap, Waiting { page: *below, children: Vec::new() }));
            }
        }
    }
    Ok(found)
}

/// An entry of a page in a pairing heap. The first child is the last of the list.
struct Near {
    entry: usize,
    children: Vec<Near>,
}

/// The entries of an index of one page, `count` of them, in the order of a scan by distance. `compare` says which of two
/// entries is nearer. PostgreSQL moves the page into a pairing heap whose shape decides between equal distances.
pub(crate) fn nearest_first(count: usize, compare: &mut dyn FnMut(usize, usize) -> Result<Ordering>) -> Result<Vec<usize>> {
    // The first of two equal ones stays on top.
    let mut join = |mut a: Near, mut b: Near| -> Result<Near> {
        Ok(if compare(a.entry, b.entry)?.is_gt() {
            b.children.push(a);
            b
        } else {
            a.children.push(b);
            a
        })
    };
    let mut heap: Option<Near> = None;
    for entry in 0..count {
        let added = Near { entry, children: Vec::new() };
        heap = Some(match heap {
            Some(root) => join(root, added)?,
            None => added,
        });
    }
    let mut out = Vec::with_capacity(count);
    while let Some(nearest) = heap {
        out.push(nearest.entry);
        let mut rest = nearest.children.into_iter().rev();
        let mut pairs = Vec::new();
        while let Some(first) = rest.next() {
            pairs.push(match rest.next() {
                Some(second) => join(first, second)?,
                None => first,
            });
        }
        heap = None;
        for pair in pairs.into_iter().rev() {
            heap = Some(match heap {
                Some(root) => join(root, pair)?,
                None => pair,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 60000 points make an index of three levels, whose cuts have many boxes that fit on both sides. The
    /// sum is over the order PostgreSQL 18.6 returns them in.
    #[test]
    fn a_large_index_is_read_in_the_order_of_postgresql() -> Result<()> {
        let point = |g: u64| ((g % 200) as f64 / 7.0, (g * 31 % 30011) as f64 / 3.0);
        let mut sorted: Vec<(u64, u64)> = (1..=60000).map(|g| (z_order(point(g).0, point(g).1), g)).collect();
        sorted.sort_unstable();
        let keys: Vec<Option<(f64, f64)>> = sorted.iter().map(|(_, g)| Some(point(*g))).collect();
        let order = scan_order(&keys, &mut || Ok(()))?;
        assert_eq!(order.len(), keys.len());
        let sum = order.iter().fold(0u64, |sum, i| sum.wrapping_mul(1_000_003) ^ sorted[*i].1);
        assert_eq!(sum, 7422488694898684276);
        Ok(())
    }

    #[test]
    fn an_index_without_or_with_few_rows_has_one_page() -> Result<()> {
        assert!(scan_order(&[], &mut || Ok(()))?.is_empty());
        assert_eq!(scan_order(&[Some((1.0, 1.0)), Some((2.0, f64::NAN)), None], &mut || Ok(()))?, [0, 1, 2]);
        Ok(())
    }
}
