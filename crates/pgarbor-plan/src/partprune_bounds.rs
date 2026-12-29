//! Partition bound storage and lookup helpers for [`super::PruneTree`] (PG `partbounds.c`, `partprune.c`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{self, PartitionBound, RangeDatum, ResolvedBound};
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::{Datum, TypeId};

use super::{EQUAL, GREATER, GREATER_EQUAL, LESS, LESS_EQUAL, PruneCalls, PruneStep, PruneValue};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Bounds {
    /// Every value in order with the partition that takes it.
    List(Vec<(Datum, usize)>),
    /// Every different bound in order; `owners[i]` takes the keys below `bounds[i]`, down to the bound before it. The last
    /// owner is that of the keys above all bounds: none.
    Range { bounds: Vec<Vec<RangeDatum>>, owners: Vec<Option<usize>> },
    Hash(HashBounds),
    /// Keys use a non-default operator class comparison function that cannot be sorted in the planner.
    Custom(Vec<ResolvedBound>),
}

/// The bounds of all partitions of a table (PG `PartitionBoundInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionBounds {
    /// The partitions in the order of PG's partition descriptor.
    pub parts: Vec<Oid>,
    /// The partition that takes the keys no other one does.
    pub default: Option<usize>,
    /// The list partition that takes NULL.
    pub(super) null: Option<usize>,
    pub(super) keys: Vec<partition::KeyOrder>,
    pub(super) bounds: Bounds,
}

/// Which partition has each remainder. PostgreSQL keeps an entry per remainder of the greatest modulus and refuses a
/// modulus that makes that array too large; this holds one per partition, whatever the moduli.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct HashBounds {
    pub(super) greatest: usize,
    /// The place in `parts` of the partition of (modulus, remainder).
    pub(super) parts: BTreeMap<(usize, usize), usize>,
    moduli: BTreeSet<usize>,
}

impl HashBounds {
    pub(super) fn add(&mut self, modulus: usize, remainder: usize, part: usize) {
        self.greatest = self.greatest.max(modulus);
        self.moduli.insert(modulus);
        self.parts.insert((modulus, remainder), part);
    }

    /// The partition of a remainder of the greatest modulus.
    pub(super) fn owner(&self, remainder: usize) -> Option<usize> {
        self.moduli.iter().find_map(|m| self.parts.get(&(*m, remainder % m)).copied())
    }
}

/// Where the keys looked for may be: positions in the arrays of [`Bounds`], and the partitions for the other keys.
#[derive(Clone, Debug, Default)]
struct Found {
    at: BTreeSet<usize>,
    /// Every hash partition, whose remainders are too many to put in `at`.
    every: bool,
    null: bool,
    default: bool,
}

/// What a search among the bounds is for.
struct Lookup<'v> {
    strategy: Option<i16>,
    values: &'v [(Datum, TypeId, Oid)],
}

impl PartitionBounds {
    /// Whether the partition in each place takes the same keys in both.
    pub(crate) fn same_as(&self, other: &PartitionBounds) -> bool {
        self.parts.len() == other.parts.len()
            && self.default == other.default
            && self.null == other.null
            && self.keys == other.keys
            && self.bounds == other.bounds
    }

    pub fn of(env: &CatalogEnv, snap: &CatalogSnapshot, rel: &Relation) -> Result<PartitionBounds> {
        let keys = partition::key_orders(env, rel);
        let types: Vec<TypeId> = keys.iter().map(|k| k.ty).collect();
        let mut parts = Vec::new();
        let mut resolved = Vec::new();
        for child in snap.ordered_children(rel.oid) {
            let Some((_, text)) = snap.relation(child).and_then(|r| r.partition_of.as_ref()) else { continue };
            parts.push(child);
            resolved.push(PartitionBound::parse(text)?.resolve(env, &types)?);
        }
        let default = resolved.iter().position(|b| matches!(b, ResolvedBound::Default));
        let mut null = None;
        let strategy = rel.partition_key.as_ref().map_or(b'r', |key| key.strategy);
        let bounds = if keys.iter().any(|k| k.cmp_proc != 0) {
            if strategy == b'l' {
                for (i, bound) in resolved.iter().enumerate() {
                    if let ResolvedBound::List(list) = bound
                        && list.iter().any(Datum::is_null) {
                            null = Some(i);
                        }
                }
            }
            Bounds::Custom(resolved)
        } else {
            match strategy {
                b'l' => {
                    let mut values: Vec<(Datum, usize)> = Vec::new();
                    for (i, bound) in resolved.iter().enumerate() {
                        let ResolvedBound::List(list) = bound else { continue };
                        for v in list {
                            if v.is_null() {
                                null = Some(i);
                            } else {
                                values.push((v.clone(), i));
                            }
                        }
                    }
                    sort(&mut values, |a, b| partition::cmp_key(env, &keys, 0, &a.0, &b.0))?;
                    Bounds::List(values)
                }
                b'h' => {
                    let modulus = |b: &ResolvedBound| match b {
                        ResolvedBound::Hash { modulus, remainder } => {
                            Some((usize::try_from(*modulus).ok().filter(|m| *m > 0)?, usize::try_from(*remainder).ok()?))
                        }
                        _ => None,
                    };
                    let mut hash = HashBounds::default();
                    for (i, bound) in resolved.iter().enumerate() {
                        let Some((modulus, remainder)) = modulus(bound) else { continue };
                        hash.add(modulus, remainder, i);
                    }
                    Bounds::Hash(hash)
                }
                _ => {
                    let mut ends: Vec<(Vec<RangeDatum>, Option<usize>)> = Vec::new();
                    for (i, bound) in resolved.iter().enumerate() {
                        let ResolvedBound::Range { lower, upper } = bound else { continue };
                        ends.push((lower.clone(), None));
                        ends.push((upper.clone(), Some(i)));
                    }
                    // Where one partition ends and the next begins, the end comes first and stands for both.
                    sort(&mut ends, |a, b| Ok(partition::cmp_bounds(env, &keys, &a.0, &b.0)?.then(b.1.is_some().cmp(&a.1.is_some()))))?;
                    let (mut bounds, mut owners): (Vec<Vec<RangeDatum>>, Vec<Option<usize>>) = (Vec::new(), Vec::new());
                    for (bound, owner) in ends {
                        if let Some(last) = bounds.last()
                            && partition::cmp_bounds(env, &keys, last, &bound)? == Ordering::Equal {
                                continue;
                            }
                        bounds.push(bound);
                        owners.push(owner);
                    }
                    owners.push(None);
                    Bounds::Range { bounds, owners }
                }
            }
        };
        Ok(PartitionBounds { parts, default, null, keys, bounds })
    }

    /// Whether any key item uses a non-default operator class comparison function.
    pub(crate) fn has_custom_cmp(&self) -> bool {
        self.keys.iter().any(|k| k.cmp_proc != 0) || matches!(self.bounds, Bounds::Custom(_))
    }

    /// Whether all keys of one of the partitions `live` come before those of the next one (PG `partitions_are_ordered`).
    pub(crate) fn in_order(&self, live: &[usize]) -> bool {
        if self.has_custom_cmp() || self.default.is_some_and(|d| live.contains(&d)) {
            return false;
        }
        match &self.bounds {
            Bounds::Range { .. } => true,
            Bounds::Hash(_) | Bounds::Custom(_) => false,
            Bounds::List(values) => {
                // A partition with a value behind one of a later partition, or with NULL and other values.
                let mut last = 0;
                let interleaved = values.iter().any(|(_, part)| {
                    let back = *part < last;
                    last = *part;
                    (back || self.null == Some(*part)) && live.contains(part)
                });
                !interleaved
            }
        }
    }

    /// Whether every key is ordered as its type orders it: an `oid_ops` key over `int4`, or a custom opclass, is not.
    pub(crate) fn by_type(&self) -> bool {
        self.keys.iter().all(|k| k.by == k.ty && k.cmp_proc == 0)
    }

    /// The collation that each column of the key places rows by.
    pub(crate) fn collations(&self) -> impl Iterator<Item = Oid> + '_ {
        self.keys.iter().map(|k| k.collation)
    }

    /// The partitions, by their place in `parts`, that `steps` leave.
    pub fn matching(&self, env: &CatalogEnv, steps: &[PruneStep], calls: &mut dyn PruneCalls) -> Result<BTreeSet<usize>> {
        if self.has_custom_cmp() {
            return Ok((0..self.parts.len()).collect());
        }
        let mut results: Vec<Found> = Vec::with_capacity(steps.len());
        for step in steps {
            let found = match step {
                PruneStep::Compare { strategy, values, nulls } => self.compare(env, *strategy, values, nulls, calls)?,
                PruneStep::Combine { of, .. } if of.is_empty() => self.all_found(),
                PruneStep::Combine { any, of } => {
                    let mut found = of.iter().map(|i| results.get(*i).ok_or_else(|| PgError::internal("invalid pruning step reference")));
                    let mut all = found.next().transpose()?.cloned().unwrap_or_default();
                    for one in found {
                        let one = one?;
                        if *any {
                            all.at.extend(&one.at);
                            all.every |= one.every;
                            all.null |= one.null;
                            all.default |= one.default;
                        } else {
                            if all.every {
                                (all.at, all.every) = (one.at.clone(), one.every);
                            } else if !one.every {
                                all.at.retain(|i| one.at.contains(i));
                            }
                            all.null &= one.null;
                            all.default &= one.default;
                        }
                    }
                    all
                }
            };
            results.push(found);
        }
        let Some(found) = results.pop() else { return Ok((0..self.parts.len()).collect()) };
        let mut out = BTreeSet::new();
        let mut default = found.default;
        if let (Bounds::Hash(hash), true) = (&self.bounds, found.every) {
            out.extend(hash.parts.values().copied());
        }
        for i in found.at {
            let owner = match &self.bounds {
                Bounds::List(values) => values.get(i).map(|v| v.1),
                Bounds::Range { owners, .. } => {
                    let owner = owners.get(i).copied().flatten();
                    // The default partition has the keys between the bounds of the others.
                    default |= owner.is_none();
                    owner
                }
                Bounds::Hash(hash) => hash.owner(i),
                Bounds::Custom(_) => None,
            };
            out.extend(owner);
        }
        out.extend(self.null.filter(|_| found.null));
        out.extend(self.default.filter(|_| default));
        Ok(out)
    }

    fn all_found(&self) -> Found {
        Found {
            at: (0..self.len()).collect(),
            every: matches!(self.bounds, Bounds::Hash(_) | Bounds::Custom(_)),
            null: self.null.is_some(),
            default: self.default.is_some(),
        }
    }

    fn len(&self) -> usize {
        match &self.bounds {
            Bounds::List(values) => values.len(),
            Bounds::Range { owners, .. } => owners.len(),
            Bounds::Hash(_) | Bounds::Custom(_) => 0,
        }
    }

    fn compare(&self, env: &CatalogEnv, strategy: Option<i16>, values: &[PruneValue], nulls: &[usize], calls: &mut dyn PruneCalls) -> Result<Found> {
        let mut known = Vec::with_capacity(values.len());
        for v in values {
            // A value that is not known yet keeps every partition: the executor prunes once it is.
            let Some(value) = calls.value(&v.expr)? else {
                return Ok(self.all_found());
            };
            // Every operator here is strict.
            if value.is_null() {
                return Ok(Found::default());
            }
            known.push((value, v.expr.ty, v.proc));
        }
        let lookup = Lookup { strategy, values: &known };
        match &self.bounds {
            Bounds::Hash(hash) => self.with_hash(hash, &lookup, nulls, calls),
            Bounds::List(list) => self.in_list(env, list, &lookup, !nulls.is_empty(), calls),
            Bounds::Range { bounds, owners } => self.in_ranges(env, bounds, owners, &lookup, !nulls.is_empty(), calls),
            Bounds::Custom(_) => Ok(self.all_found()),
        }
    }

    fn with_hash(&self, bounds: &HashBounds, lookup: &Lookup<'_>, nulls: &[usize], calls: &mut dyn PruneCalls) -> Result<Found> {
        if lookup.values.len() + nulls.len() != self.keys.len() || bounds.parts.is_empty() {
            return Ok(Found { every: true, ..Found::default() });
        }
        let mut hash = 0u64;
        let columns = self.keys.iter().enumerate().filter(|(i, _)| !nulls.contains(i));
        for ((_, key), (value, ty, proc)) in columns.zip(lookup.values) {
            let collation = &key.collation;
            let seed = Datum::Int8(partition::HASH_PARTITION_SEED as i64);
            let Some(hashed) = calls.call(*proc, *collation, [(value.clone(), *ty), (seed, TypeId::INT8)], TypeId::INT8)? else {
                return Ok(Found { every: true, ..Found::default() });
            };
            let Datum::Int8(h) = hashed else {
                return Err(PgError::internal("extended hash function did not return bigint"));
            };
            hash = partition::hash_combine64(hash, h as u64);
        }
        Ok(Found { at: BTreeSet::from([(hash % bounds.greatest as u64) as usize]), ..Found::default() })
    }

    /// `bound`, a value of key column `i`, against the value to look for.
    /// Returns `Ok(None)` when the comparison support function cannot be evaluated yet.
    fn against(&self, env: &CatalogEnv, i: usize, bound: &Datum, value: &(Datum, TypeId, Oid), calls: &mut dyn PruneCalls) -> Result<Option<Ordering>> {
        let (value, ty, proc) = value;
        if *proc == 0 {
            return partition::cmp_key(env, &self.keys, i, bound, value).map(Some);
        }
        let (key, collation) = self.keys.get(i).map_or((TypeId::TEXT, 0), |k| (k.by, k.collation));
        let Some(result) = calls.call(*proc, collation, [(bound.clone(), key), (value.clone(), *ty)], TypeId::INT4)? else {
            return Ok(None);
        };
        match result {
            Datum::Int4(n) => Ok(Some(n.cmp(&0))),
            _ => Err(PgError::internal("comparison function did not return integer")),
        }
    }

    fn in_list(&self, env: &CatalogEnv, list: &[(Datum, usize)], lookup: &Lookup<'_>, null: bool, calls: &mut dyn PruneCalls) -> Result<Found> {
        let default = self.default.is_some();
        if null {
            return Ok(Found { null: self.null.is_some(), default: self.null.is_none() && default, ..Found::default() });
        }
        if list.is_empty() {
            return Ok(Found { default, ..Found::default() });
        }
        let Some(value) = lookup.values.first() else {
            return Ok(Found { at: (0..list.len()).collect(), default, ..Found::default() });
        };
        let Some((last, same)) = last_not_above(list.len(), |i| self.against(env, 0, &list[i].0, value, calls))? else {
            return Ok(self.all_found());
        };
        let at: BTreeSet<usize> = match lookup.strategy {
            None => {
                let mut at: BTreeSet<usize> = (0..list.len()).collect();
                if let Some(i) = last.filter(|_| same) {
                    at.remove(&i);
                }
                at
            }
            Some(EQUAL) => {
                let at: BTreeSet<usize> = last.filter(|_| same).into_iter().collect();
                return Ok(Found { default: at.is_empty() && default, at, ..Found::default() });
            }
            Some(strategy @ (GREATER | GREATER_EQUAL)) => {
                let first = last.map_or(0, |i| if same && strategy == GREATER_EQUAL { i } else { i + 1 });
                (first..list.len()).collect()
            }
            Some(strategy) => {
                let end = last.map_or(0, |i| if same && strategy == LESS { i } else { i + 1 });
                (0..end).collect()
            }
        };
        // Between the values of a list there may always be others.
        Ok(Found { at, default, ..Found::default() })
    }

    fn in_ranges(
        &self,
        env: &CatalogEnv,
        bounds: &[Vec<RangeDatum>],
        owners: &[Option<usize>],
        lookup: &Lookup<'_>,
        null: bool,
        calls: &mut dyn PruneCalls,
    ) -> Result<Found> {
        let values = lookup.values;
        let default = self.default.is_some();
        // A row with a NULL in its key is in no range.
        if bounds.is_empty() || null {
            return Ok(Found { default, ..Found::default() });
        }
        let (mut first, mut last) = (0, bounds.len());
        // Every key that is not NULL: the gaps are part of the result, so that an intersection with other steps
        // keeps the ranges that only the default partition has.
        if values.is_empty() {
            return Ok(Found { at: (first..=last).collect(), default, ..Found::default() });
        }
        let partial = values.len() < self.keys.len();
        let mut cmp = |i: usize| -> Result<Option<Ordering>> {
            for (n, value) in values.iter().enumerate() {
                let o = match bounds[i].get(n) {
                    Some(RangeDatum::MinValue) => Ordering::Less,
                    Some(RangeDatum::MaxValue) | None => Ordering::Greater,
                    Some(RangeDatum::Value(bound)) => match self.against(env, n, bound, value, calls)? {
                        Some(o) => o,
                        None => return Ok(None),
                    },
                };
                if o != Ordering::Equal {
                    return Ok(Some(o));
                }
            }
            Ok(Some(Ordering::Equal))
        };
        let Some((at, same)) = last_not_above(bounds.len(), &mut cmp)? else {
            return Ok(self.all_found());
        };
        // With values for the first columns only, several bounds in a row may begin with them. `at` is one of these.
        // Walks over the bounds that begin with the values, one way, and returns the last one reached.
        let mut walk = |from: usize, up: bool| -> Result<Option<usize>> {
            let mut i = from;
            loop {
                let next = if up { Some(i + 1).filter(|n| *n < bounds.len()) } else { i.checked_sub(1) };
                match next {
                    Some(n) => match cmp(n)? {
                        Some(Ordering::Equal) => i = n,
                        Some(_) => break,
                        None => return Ok(None),
                    },
                    None => break,
                }
            }
            Ok(Some(i))
        };
        match (lookup.strategy, at) {
            (Some(EQUAL), Some(i)) if same && partial => {
                let (Some(low), Some(high)) = (walk(i, false)?, walk(i, true)?) else {
                    return Ok(self.all_found());
                };
                // The keys below the first of these bounds do not begin with the values if it is the least such key.
                let least = matches!(bounds[low].get(values.len()), Some(RangeDatum::MinValue));
                // PG `get_matching_range_bounds`: mirror image for (prefix, MAXVALUE); no row with this prefix sorts above it.
                let most = matches!(bounds[high].get(values.len()), Some(RangeDatum::MaxValue));
                let at = (low + usize::from(least)..=high + usize::from(!most)).collect();
                return Ok(Found { at, default, ..Found::default() });
            }
            (Some(EQUAL), at) => {
                return Ok(Found { at: BTreeSet::from([at.map_or(0, |i| i + 1)]), default: partial && default, ..Found::default() });
            }
            // The least bound that begins with the values is the upper bound of the partition that may hold them, even
            // when it is exactly (prefix, MINVALUE) (PostgreSQL `get_matching_range_bounds`, BTGreaterEqualStrategyNumber).
            (Some(GREATER_EQUAL), Some(i)) if same && partial => {
                let Some(low) = walk(i, false)? else { return Ok(self.all_found()) };
                first = low;
            }
            (Some(GREATER), Some(i)) if same && partial => {
                let Some(high) = walk(i, true)? else { return Ok(self.all_found()) };
                first = high + 1;
            }
            (Some(GREATER | GREATER_EQUAL), at) => first = at.map_or(0, |i| i + 1),
            (Some(LESS_EQUAL), Some(i)) if same && partial => {
                let Some(high) = walk(i, true)? else { return Ok(self.all_found()) };
                // A bound that is exactly (prefix, MAXVALUE) leaves nothing above it that begins with the values.
                last = if matches!(bounds[high].get(values.len()), Some(RangeDatum::MaxValue)) { high } else { high + 1 };
            }
            (Some(LESS), Some(i)) if same && partial => {
                let Some(low) = walk(i, false)? else { return Ok(self.all_found()) };
                last = low;
            }
            (Some(LESS), Some(i)) if same => last = i,
            (Some(LESS | LESS_EQUAL), at) => last = at.map_or(0, |i| i + 1),
            _ => return Err(PgError::internal("invalid strategy number for range partitions")),
        }
        // No key is below MINVALUE or above MAXVALUE: that is no room for the default partition. As in PostgreSQL this
        // is only known from the first key: with more values a gap may still hold rows that the bound does not cover.
        if values.len() == 1 {
            if first < bounds.len() && owners[first].is_none() && matches!(bounds[first].first(), Some(RangeDatum::MinValue)) {
                first += 1;
            }
            if last >= 1 && owners[last].is_none() && matches!(bounds[last - 1].first(), Some(RangeDatum::MaxValue)) {
                last -= 1;
            }
        }
        Ok(Found { at: (first..=last).collect(), default: partial && default, ..Found::default() })
    }
}

/// The last of `n` bounds in ascending order that is not above the value looked for, and whether it is equal to it.
/// `cmp` tells the order of a bound against the value. Returns `Ok(None)` if a comparison cannot be evaluated yet.
fn last_not_above(n: usize, mut cmp: impl FnMut(usize) -> Result<Option<Ordering>>) -> Result<Option<(Option<usize>, bool)>> {
    // `low` bounds are not above the value, those from `high` on are.
    let (mut low, mut high) = (0, n);
    while low < high {
        let middle = (low + high - 1) / 2;
        let Some(ord) = cmp(middle)? else { return Ok(None) };
        match ord {
            Ordering::Equal => return Ok(Some((Some(middle), true))),
            Ordering::Less => low = middle + 1,
            Ordering::Greater => high = middle,
        }
    }
    Ok(Some((low.checked_sub(1), false)))
}

/// Sort by a comparison that can fail.
fn sort<T>(items: &mut [T], mut cmp: impl FnMut(&T, &T) -> Result<Ordering>) -> Result<()> {
    let mut failed = Ok(());
    items.sort_by(|a, b| {
        cmp(a, b).unwrap_or_else(|e| {
            failed = Err(e);
            Ordering::Equal
        })
    });
    failed
}
