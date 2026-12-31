//! What an index keeps about the values of a range of rows, or of one row.
//!
//! Stored form, per key column: flags (1 = NULLs seen, and at most one form of values), then
//! * 2, bounds: smallest and largest `keycodec` encoding, each with a u32 BE length (minmax; empty
//!   for a class whose rows are all rechecked),
//! * 4, intervals: count u32 BE, then that many pairs as above (minmax-multi),
//! * 8, Bloom filter: hash count u32 BE, then the bits with a u32 BE length,
//! * 16, hashes: count u32 BE, then u64 BE each (a row of a Bloom column).
//!
//! Encodings longer than [`MAX_BOUND`] are rounded outwards.
use pgarbor_catalog::index_am::{int_option, opclass_real, KeyRule};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{PgError, Result};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::{Datum, TypeId};

use super::{corrupt, take, take_u32, take_u64, take_value, DEFAULT_PAGES_PER_RANGE};
use crate::index_method::rule;
use crate::tabledesc::IndexDesc;

/// Longest key encoding kept as is in a summary.
const MAX_BOUND: usize = 256;
/// `MINMAX_MULTI_DEFAULT_VALUES_PER_PAGE`.
const DEFAULT_VALUES_PER_RANGE: i64 = 32;
/// `BLOOM_DEFAULT_NDISTINCT_PER_RANGE` (negative: a share of the rows of a range).
const DEFAULT_NDISTINCT: f64 = -0.1;
/// `BLOOM_DEFAULT_FALSE_POSITIVE_RATE`.
const DEFAULT_FALSE_POSITIVE_RATE: f64 = 0.01;
/// `BLOOM_MIN_NDISTINCT_PER_RANGE`.
const MIN_NDISTINCT: f64 = 16.0;
/// `MaxHeapTuplesPerPage`.
const MAX_ROWS_PER_PAGE: f64 = 291.0;
/// `BloomMaxFilterSize`: the bytes of the largest filter that fits an index page.
const MAX_FILTER_BYTES: u64 = 8144;

/// How the values of one key column are summarized.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    MinMax,
    /// Only that there are values.
    Present,
    /// Intervals with at most this many boundary values.
    Multi(usize),
    Bloom { bytes: u32, hashes: u32 },
}

impl Kind {
    /// The kind of each key column of `idx`.
    pub(super) fn of(idx: &IndexDesc) -> Result<Vec<Kind>> {
        (0..idx.key_cols.len())
            .map(|column| {
                let options = idx.key_options.get(column).map(Vec::as_slice).unwrap_or_default();
                Ok(match rule(idx, column)? {
                    KeyRule::Scan => Kind::Present,
                    KeyRule::MinMaxMulti => {
                        let n = int_option(options, "values_per_range", DEFAULT_VALUES_PER_RANGE);
                        Kind::Multi(usize::try_from(n).unwrap_or(32).max(2))
                    }
                    KeyRule::Bloom => Kind::bloom(idx, options)?,
                    _ => Kind::MinMax,
                })
            })
            .collect()
    }

    /// The size of the filter (`brin_bloom_get_ndistinct`, `bloom_filter_size`).
    fn bloom(idx: &IndexDesc, options: &[String]) -> Result<Kind> {
        let pages = int_option(&idx.options, "pages_per_range", DEFAULT_PAGES_PER_RANGE).max(1);
        let rows = MAX_ROWS_PER_PAGE * pages as f64;
        let mut distinct = opclass_real(options, "n_distinct_per_range").unwrap_or(DEFAULT_NDISTINCT);
        if distinct < 0.0 {
            distinct *= -rows;
        }
        let distinct = distinct.max(MIN_NDISTINCT).min(rows).trunc();
        let rate = opclass_real(options, "false_positive_rate").unwrap_or(DEFAULT_FALSE_POSITIVE_RATE);
        let ln2 = std::f64::consts::LN_2;
        let bits = (-(distinct * rate.ln()) / (ln2 * ln2)).ceil();
        let bytes = (bits / 8.0).ceil();
        let hashes = (ln2 * bytes * 8.0 / distinct).round().max(1.0);
        Ok(Kind::Bloom { bytes: bytes as u32, hashes: hashes as u32 })
    }
}

pub(super) fn encoded(env: &dyn TypeEnv, ty: TypeId, v: &Datum) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    keycodec::encode_value(env, &KeyColumn::asc(ty), v, &mut out)?;
    Ok(out)
}

/// A hash of a key encoding (FNV-1a, then the splitmix64 finalizer). Stored in filters: ON-DISK FORMAT.
pub(super) fn hash(v: &[u8]) -> u64 {
    let mut h = v.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3));
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// The bit positions of `hash` in a filter of `len` bytes, by double hashing.
fn positions(hash: u64, hashes: u32, len: usize) -> impl Iterator<Item = (usize, u8)> {
    let (first, step, bits) = (hash & 0xffff_ffff, (hash >> 32) | 1, (len as u64 * 8).max(1));
    (0..u64::from(hashes)).map(move |i| {
        let bit = (first + i * step) % bits;
        ((bit / 8) as usize, 1u8 << (bit % 8))
    })
}

fn round_down(v: &[u8]) -> Vec<u8> {
    v[..v.len().min(MAX_BOUND)].to_vec()
}

fn round_up(v: &[u8]) -> Vec<u8> {
    if v.len() <= MAX_BOUND {
        return v.to_vec();
    }
    prefix_upper_bound(&v[..MAX_BOUND]).unwrap_or_else(|| v.to_vec())
}

/// How far apart two encodings are, read as binary fractions. Only chooses which intervals to join.
fn distance(a: &[u8], b: &[u8]) -> f64 {
    let at = |v: &[u8], i: usize| f64::from(v.get(i).copied().unwrap_or(0));
    let (mut sum, mut scale) = (0.0, 1.0);
    for i in 0..a.len().max(b.len()) {
        sum += (at(b, i) - at(a, i)) * scale;
        scale /= 256.0;
    }
    sum
}

type Interval = (Vec<u8>, Vec<u8>);

/// Boundary values the intervals hold; a single point is one.
fn boundaries(intervals: &[Interval]) -> usize {
    intervals.iter().map(|(lo, hi)| if lo == hi { 1 } else { 2 }).sum()
}

/// Join the closest neighbours until at most `most` boundary values remain.
fn compact(intervals: &mut Vec<Interval>, most: usize) {
    let mut count = boundaries(intervals);
    while count > most && intervals.len() > 1 {
        let gap = |i: usize| distance(&intervals[i].1, &intervals[i + 1].0);
        let mut best = (0, gap(0));
        for i in 1..intervals.len() - 1 {
            let g = gap(i);
            if g < best.1 {
                best = (i, g);
            }
        }
        let before = boundaries(&intervals[best.0..best.0 + 2]);
        let next = intervals.remove(best.0 + 1);
        intervals[best.0].1 = next.1;
        count = count - before + boundaries(&intervals[best.0..=best.0]);
    }
}

/// Add an interval to a sorted list of disjoint ones.
fn insert(intervals: &mut Vec<Interval>, (mut lo, mut hi): Interval) {
    let start = intervals.partition_point(|(_, h)| *h < lo);
    let end = start + intervals[start..].partition_point(|(l, _)| *l <= hi);
    if start < end {
        lo = lo.min(intervals[start].0.clone());
        hi = hi.max(intervals[end - 1].1.clone());
    }
    intervals.splice(start..end, [(lo, hi)]);
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum Values {
    /// Only NULLs, or nothing, was seen.
    #[default]
    None,
    Bounds(Interval),
    Intervals(Vec<Interval>),
    Filter { hashes: u32, bits: Vec<u8> },
    Hashes(Vec<u64>),
}

impl Values {
    pub(super) fn intervals(&self) -> impl Iterator<Item = (&Vec<u8>, &Vec<u8>)> {
        let all: &[Interval] = match self {
            Values::Bounds(one) => std::slice::from_ref(one),
            Values::Intervals(many) => many,
            _ => &[],
        };
        all.iter().map(|(lo, hi)| (lo, hi))
    }

    /// Whether a value with this hash may be among them.
    pub(super) fn may_hold(&self, hash: u64) -> bool {
        match self {
            Values::Filter { hashes, bits } => {
                positions(hash, *hashes, bits.len()).all(|(byte, mask)| bits.get(byte).is_some_and(|b| b & mask != 0))
            }
            Values::Hashes(all) => all.contains(&hash),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ColumnSummary {
    pub(super) nulls: bool,
    pub(super) values: Values,
}

impl ColumnSummary {
    fn add(&mut self, kind: Kind, other: Values) -> Result<()> {
        match (kind, other) {
            (_, Values::None) => {}
            (Kind::Bloom { bytes, hashes }, Values::Hashes(add)) => {
                if self.values == Values::None {
                    if u64::from(bytes) > MAX_FILTER_BYTES {
                        let message = format!("the bloom filter is too large ({bytes} > {MAX_FILTER_BYTES})");
                        return Err(PgError::internal(message));
                    }
                    self.values = Values::Filter { hashes, bits: vec![0; bytes as usize] };
                }
                let Values::Filter { hashes, bits } = &mut self.values else { return Err(corrupt()) };
                for h in add {
                    for (byte, mask) in positions(h, *hashes, bits.len()) {
                        if let Some(b) = bits.get_mut(byte) {
                            *b |= mask;
                        }
                    }
                }
            }
            (Kind::Multi(most), Values::Intervals(add)) => {
                if self.values == Values::None {
                    self.values = Values::Intervals(Vec::new());
                }
                let Values::Intervals(all) = &mut self.values else { return Err(corrupt()) };
                add.into_iter().for_each(|one| insert(all, one));
                // Room to collect before joining, as PostgreSQL's build buffer has.
                if boundaries(all) > most * 2 {
                    compact(all, most);
                }
            }
            (Kind::MinMax | Kind::Present, Values::Bounds((lo, hi))) => {
                self.values = Values::Bounds(match std::mem::take(&mut self.values) {
                    Values::Bounds((lo2, hi2)) => (lo.min(lo2), hi.max(hi2)),
                    _ => (lo, hi),
                });
            }
            _ => return Err(corrupt()),
        }
        Ok(())
    }

    fn covers(&self, other: &ColumnSummary) -> bool {
        (self.nulls || !other.nulls)
            && match &other.values {
                Values::None => true,
                Values::Hashes(all) => all.iter().all(|h| self.values.may_hold(*h)),
                values => values.intervals().all(|(lo2, hi2)| self.values.intervals().any(|(lo, hi)| lo <= lo2 && hi2 <= hi)),
            }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Summary(pub(super) Vec<ColumnSummary>);

impl Summary {
    /// Summary of no rows.
    pub(super) fn empty(columns: usize) -> Summary {
        Summary(vec![ColumnSummary::default(); columns])
    }

    pub(super) fn of_row(env: &dyn TypeEnv, idx: &IndexDesc, kinds: &[Kind], keys: &[Datum]) -> Result<Summary> {
        let mut out = Summary::empty(keys.len());
        for (((c, k), v), kind) in out.0.iter_mut().zip(&idx.key_cols).zip(keys).zip(kinds) {
            if v.is_null() {
                c.nulls = true;
                continue;
            }
            c.values = match kind {
                Kind::Present => Values::Bounds((Vec::new(), Vec::new())),
                _ => {
                    let e = encoded(env, k.ty, v)?;
                    match kind {
                        Kind::Bloom { .. } => Values::Hashes(vec![hash(&e)]),
                        Kind::Multi(_) => Values::Intervals(vec![(round_down(&e), round_up(&e))]),
                        _ => Values::Bounds((round_down(&e), round_up(&e))),
                    }
                }
            };
        }
        Ok(out)
    }

    pub(super) fn merge(&mut self, kinds: &[Kind], other: Summary) -> Result<()> {
        for ((a, b), kind) in self.0.iter_mut().zip(other.0).zip(kinds) {
            a.nulls |= b.nulls;
            a.add(*kind, b.values)?;
        }
        Ok(())
    }

    /// Bring a summary that has all its values to the size it is stored with.
    pub(super) fn finish(&mut self, kinds: &[Kind]) {
        for (c, kind) in self.0.iter_mut().zip(kinds) {
            if let (Kind::Multi(most), Values::Intervals(all)) = (kind, &mut c.values) {
                compact(all, *most);
            }
        }
    }

    pub(super) fn covers(&self, other: &Summary) -> bool {
        self.0.iter().zip(&other.0).all(|(a, b)| a.covers(b))
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for c in &self.0 {
            let form = match &c.values {
                Values::None => 0,
                Values::Bounds(_) => 2,
                Values::Intervals(_) => 4,
                Values::Filter { .. } => 8,
                Values::Hashes(_) => 16,
            };
            out.push(u8::from(c.nulls) | form);
            match &c.values {
                Values::None => {}
                Values::Bounds((lo, hi)) => {
                    put_value(&mut out, lo)?;
                    put_value(&mut out, hi)?;
                }
                Values::Intervals(all) => {
                    put_len(&mut out, all.len())?;
                    for (lo, hi) in all {
                        put_value(&mut out, lo)?;
                        put_value(&mut out, hi)?;
                    }
                }
                Values::Filter { hashes, bits } => {
                    out.extend_from_slice(&hashes.to_be_bytes());
                    put_value(&mut out, bits)?;
                }
                Values::Hashes(all) => {
                    put_len(&mut out, all.len())?;
                    all.iter().for_each(|h| out.extend_from_slice(&h.to_be_bytes()));
                }
            }
        }
        Ok(out)
    }

    pub(super) fn decode(mut raw: &[u8], columns: usize) -> Result<Summary> {
        let mut out = Summary::empty(columns);
        for c in &mut out.0 {
            let flags = take(&mut raw, 1)?[0];
            c.nulls = flags & 1 != 0;
            c.values = match flags & !1 {
                0 => Values::None,
                2 => Values::Bounds((take_value(&mut raw)?, take_value(&mut raw)?)),
                4 => {
                    let n = usize::try_from(take_u32(&mut raw)?).map_err(|_| corrupt())?;
                    Values::Intervals(
                        std::iter::repeat_with(|| Ok((take_value(&mut raw)?, take_value(&mut raw)?)))
                            .take(n)
                            .collect::<Result<_>>()?,
                    )
                }
                8 => Values::Filter { hashes: take_u32(&mut raw)?, bits: take_value(&mut raw)? },
                16 => {
                    let n = usize::try_from(take_u32(&mut raw)?).map_err(|_| corrupt())?;
                    Values::Hashes(std::iter::repeat_with(|| take_u64(&mut raw)).take(n).collect::<Result<_>>()?)
                }
                _ => return Err(corrupt()),
            };
        }
        if raw.is_empty() {
            Ok(out)
        } else {
            Err(corrupt())
        }
    }
}

fn put_len(out: &mut Vec<u8>, n: usize) -> Result<()> {
    let n = u32::try_from(n).map_err(|_| PgError::internal("index summary value is too long"))?;
    out.extend_from_slice(&n.to_be_bytes());
    Ok(())
}

fn put_value(out: &mut Vec<u8>, v: &[u8]) -> Result<()> {
    put_len(out, v.len())?;
    out.extend_from_slice(v);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(v: u8) -> Values {
        Values::Intervals(vec![(vec![v], vec![v])])
    }

    #[test]
    fn multi_keeps_the_widest_gaps_within_its_size() {
        let mut c = ColumnSummary::default();
        for v in [1u8, 100, 2, 101, 200, 3] {
            c.add(Kind::Multi(5), point(v)).expect("point");
        }
        let mut s = Summary(vec![c]);
        s.finish(&[Kind::Multi(5)]);
        let kept: Vec<_> = s.0[0].values.intervals().map(|(lo, hi)| (lo[0], hi[0])).collect();
        // An interval counts as two boundary values and a point as one: five in all.
        assert_eq!(kept, vec![(1, 3), (100, 100), (101, 101), (200, 200)]);
        assert_eq!(Summary::decode(&s.encode().expect("encode"), 1).expect("decode"), s);
    }

    #[test]
    fn bloom_holds_what_was_added() {
        // PostgreSQL's size for 29 distinct values at a rate of 0.01: 35 bytes, 7 hashes.
        let kind = Kind::Bloom { bytes: 35, hashes: 7 };
        let mut c = ColumnSummary::default();
        for v in 0..29u32 {
            c.add(kind, Values::Hashes(vec![hash(&v.to_be_bytes())])).expect("hash");
        }
        assert!((0..29u32).all(|v| c.values.may_hold(hash(&v.to_be_bytes()))));
        let false_positives = (1000..2000u32).filter(|v| c.values.may_hold(hash(&v.to_be_bytes()))).count();
        assert!(false_positives < 60, "{false_positives}");
    }
}
