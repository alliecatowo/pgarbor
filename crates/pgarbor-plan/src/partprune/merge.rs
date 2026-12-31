//! Which partitions of two sides of a join can have equal keys, where their bounds differ (PG
//! `partition_bounds_merge`). A side is a table or a join that is already divided.
//!
//! Partitions are matched in pairs. A partition that has to be matched with two of the other side ends the attempt, and
//! so does a partition without a match whose rows the join keeps. No equality matches NULL: the partitions that take it
//! are paired with each other only if neither has another partner.
use pgarbor_catalog::partition::{self, RangeDatum};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Result;
use pgarbor_types::Datum;

use super::{Bounds, PartitionBounds};

/// The keys that rows of one partition, or of the partitions joined into one, can have.
#[derive(Clone, Default)]
struct Keys {
    values: Vec<Datum>,
    ranges: Vec<(Vec<RangeDatum>, Vec<RangeDatum>)>,
    null: bool,
    /// Also every key that no partition of its side names.
    default: bool,
}

impl Keys {
    fn add(&mut self, other: &Keys) {
        self.values.extend_from_slice(&other.values);
        self.ranges.extend_from_slice(&other.ranges);
        self.null |= other.null;
        self.default |= other.default;
    }
}

#[derive(Clone)]
struct Part {
    keys: Keys,
    /// The place of each table's partition, for the tables of this side.
    places: Vec<Option<usize>>,
}

/// A merged partition side and the paired partition indices from the two input sides.
pub(crate) type MergedPartPairs = (Side, Vec<(Option<usize>, Option<usize>)>);

/// One side of a join, divided into partitions.
#[derive(Clone)]
pub(crate) struct Side {
    parts: Vec<Part>,
    /// The keys that the partitions name, those left out of the query too: the others belong to a default partition.
    named: Keys,
}

impl std::fmt::Debug for Side {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Side").field("parts", &self.parts.len()).finish_non_exhaustive()
    }
}

impl Side {
    /// The parts by their places in one list, as the side `at` of two.
    fn one_of_two(&self, at: usize) -> Side {
        let own = |(i, part): (usize, &Part)| {
            let place = part.places.iter().flatten().next().copied().unwrap_or(i);
            let mut places = vec![None; 2];
            places[at] = Some(place);
            Part { keys: part.keys.clone(), places }
        };
        Side { parts: self.parts.iter().enumerate().map(own).collect(), named: self.named.clone() }
    }

    /// The places of the partitions, table by table, for each partition in the order of their keys.
    pub(crate) fn groups(self, env: &CatalogEnv, like: &PartitionBounds) -> Result<Vec<Vec<Option<usize>>>> {
        Ok(self.in_order(env, like)?.into_iter().map(|p| p.places).collect())
    }

    fn in_order(mut self, env: &CatalogEnv, like: &PartitionBounds) -> Result<Vec<Part>> {
        let mut out: Vec<Part> = Vec::with_capacity(self.parts.len());
        for part in self.parts.drain(..) {
            let mut at = out.len();
            while at > 0 && like.comes_first(env, &part.keys, &out[at - 1].keys)? {
                at -= 1;
            }
            out.insert(at, part);
        }
        Ok(out)
    }
}

impl PartitionBounds {
    fn keys_of(&self, place: usize) -> Keys {
        let mut keys = Keys { null: self.null == Some(place), default: self.default == Some(place), ..Keys::default() };
        match &self.bounds {
            Bounds::List(values) => keys.values = values.iter().filter(|v| v.1 == place).map(|v| v.0.clone()).collect(),
            Bounds::Range { bounds, owners } => {
                for (i, pair) in bounds.windows(2).enumerate() {
                    if owners.get(i + 1) == Some(&Some(place)) {
                        keys.ranges.push((pair[0].clone(), pair[1].clone()));
                    }
                }
            }
            Bounds::Hash(_) | Bounds::Custom(_) => {}
        }
        keys
    }

    /// Table `table` of `tables` as a side, with the partitions in the places `live`.
    pub(crate) fn side(&self, table: usize, tables: usize, live: &[usize]) -> Side {
        let mut named = Keys::default();
        (0..self.parts.len()).for_each(|place| named.add(&self.keys_of(place)));
        let parts = live
            .iter()
            .map(|&place| {
                let mut places = vec![None; tables];
                if let Some(slot) = places.get_mut(table) {
                    *slot = Some(place);
                }
                Part { keys: self.keys_of(place), places }
            })
            .collect();
        Side { parts, named }
    }

    /// Whether the bounds of `other` can be merged with these at all.
    pub(crate) fn mergeable(&self, other: &PartitionBounds) -> bool {
        !self.has_custom_cmp()
            && !other.has_custom_cmp()
            && self.keys == other.keys
            && matches!((&self.bounds, &other.bounds), (Bounds::List(_), Bounds::List(_)) | (Bounds::Range { .. }, Bounds::Range { .. }))
    }

    /// Whether two parts can both have a key.
    fn share(&self, env: &CatalogEnv, a: &Keys, b: &Keys) -> Result<bool> {
        if a.default && b.default {
            return Ok(true);
        }
        for x in &a.values {
            for y in &b.values {
                if partition::cmp_key(env, &self.keys, 0, x, y)?.is_eq() {
                    return Ok(true);
                }
            }
        }
        for x in &a.ranges {
            for y in &b.ranges {
                if partition::cmp_bounds(env, &self.keys, &x.0, &y.1)?.is_lt() && partition::cmp_bounds(env, &self.keys, &y.0, &x.1)?.is_lt() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Whether `keys` has a key that `named` leaves to a default partition. NULL is left out: no equality matches it.
    fn goes_beyond(&self, env: &CatalogEnv, keys: &Keys, named: &Keys) -> Result<bool> {
        'values: for value in &keys.values {
            for other in &named.values {
                if partition::cmp_key(env, &self.keys, 0, value, other)?.is_eq() {
                    continue 'values;
                }
            }
            return Ok(true);
        }
        for (from, to) in &keys.ranges {
            let mut reached = from;
            // Every step ends at another bound, so there are no more steps than ranges.
            for _ in 0..=named.ranges.len() {
                for (start, end) in &named.ranges {
                    if partition::cmp_bounds(env, &self.keys, start, reached)?.is_le() && partition::cmp_bounds(env, &self.keys, reached, end)?.is_lt() {
                        reached = end;
                    }
                }
            }
            if partition::cmp_bounds(env, &self.keys, reached, to)?.is_lt() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The least bound or value of a part; `None` for one with no keys but NULL and those of a default partition.
    fn comes_first(&self, env: &CatalogEnv, a: &Keys, b: &Keys) -> Result<bool> {
        // Default partitions trail non-default ones even after absorbing matched ranges from the other side.
        if a.default != b.default {
            return Ok(!a.default);
        }
        let mut low_a: Option<&Vec<RangeDatum>> = None;
        for (from, _) in &a.ranges {
            if match low_a {
                Some(low) => partition::cmp_bounds(env, &self.keys, from, low)?.is_lt(),
                None => true,
            } {
                low_a = Some(from);
            }
        }
        for (from, _) in &b.ranges {
            if let Some(low) = low_a
                && partition::cmp_bounds(env, &self.keys, from, low)?.is_lt() {
                    return Ok(false);
                }
        }
        if low_a.is_some() {
            return Ok(true);
        }
        if !b.ranges.is_empty() || a.values.is_empty() {
            return Ok(false);
        }
        'mine: for x in &a.values {
            for y in &b.values {
                if !partition::cmp_key(env, &self.keys, 0, x, y)?.is_lt() {
                    continue 'mine;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// The two rels `a` and `b` as one (PG `partition_bounds_merge`), and the places of the partitions of each that are
    /// joined with each other, in the order of their keys. `None` if they cannot be joined part by part.
    pub(crate) fn merge_pair(&self, env: &CatalogEnv, a: &Side, b: &Side, keep_a: bool, keep_b: bool) -> Result<Option<MergedPartPairs>> {
        let Some(merged) = self.merge_sides(env, a.one_of_two(0), b.one_of_two(1), keep_a, keep_b)? else { return Ok(None) };
        let named = merged.named.clone();
        let parts = merged.in_order(env, self)?;
        let pairs = parts.iter().map(|p| (p.places.first().copied().flatten(), p.places.get(1).copied().flatten())).collect();
        let parts = parts.into_iter().enumerate().map(|(i, p)| Part { places: vec![Some(i)], ..p }).collect();
        Ok(Some((Side { parts, named }, pairs)))
    }

    /// The sides `a` and `b` of a join as one, which keeps the rows of `a` without a partner if `keep_a`, and likewise
    /// for `b`. `None` if the join cannot be done part by part. `like` is any of the tables, for how keys compare.
    pub(crate) fn merge_sides(&self, env: &CatalogEnv, a: Side, b: Side, keep_a: bool, keep_b: bool) -> Result<Option<Side>> {
        let mut partner: Vec<Option<usize>> = vec![None; b.parts.len()];
        let mut matched = Vec::with_capacity(a.parts.len());
        for (i, x) in a.parts.iter().enumerate() {
            let mut found = None;
            for (j, y) in b.parts.iter().enumerate() {
                let meet = self.share(env, &x.keys, &y.keys)?
                    || (x.keys.default && self.goes_beyond(env, &y.keys, &a.named)?)
                    || (y.keys.default && self.goes_beyond(env, &x.keys, &b.named)?);
                if !meet {
                    continue;
                }
                if found.replace(j).is_some() || partner.get_mut(j).and_then(|p| p.replace(i)).is_some() {
                    return Ok(None);
                }
            }
            matched.push(found);
        }
        // PG `merge_null_partitions`: NULL never equals NULL, so only pair NULL partitions when an outer join keeps them.
        if keep_a || keep_b {
            let null = b.parts.iter().enumerate().find(|(j, y)| y.keys.null && partner.get(*j) == Some(&None)).map(|(j, _)| j);
            if let Some((i, j)) = a.parts.iter().position(|x| x.keys.null).zip(null)
                && let (Some(found @ None), Some(taken)) = (matched.get_mut(i), partner.get_mut(j)) {
                    (*found, *taken) = (Some(j), Some(i));
                }
        }
        let mut joined = Vec::with_capacity(a.parts.len());
        for (x, found) in a.parts.iter().zip(matched) {
            match found.and_then(|j| b.parts.get(j)) {
                Some(y) => {
                    let mut keys = x.keys.clone();
                    keys.add(&y.keys);
                    // PG `process_outer_partition` / `process_inner_partition` / `merge_default_partitions`:
                    // a merged partition acts as default only if both sides are default or an outer join keeps a default side.
                    keys.default = (x.keys.default && y.keys.default)
                        || (x.keys.default && keep_a)
                        || (y.keys.default && keep_b);
                    let places = x.places.iter().zip(&y.places).map(|(p, q)| p.or(*q)).collect();
                    joined.push(Part { keys, places });
                }
                None if keep_a => return Ok(None),
                None => {}
            }
        }
        if keep_b && partner.iter().any(Option::is_none) {
            return Ok(None);
        }
        let mut named = a.named;
        named.add(&b.named);
        Ok(Some(Side { parts: joined, named }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_types::TypeId;

    fn int_key() -> partition::KeyOrder {
        partition::KeyOrder { ty: TypeId::INT4, by: TypeId::INT4, collation: 0, cmp_proc: 0 }
    }

    fn range_bounds(parts: Vec<pgarbor_common::Oid>, ranges: Vec<(Option<usize>, i32, i32)>, default: Option<usize>) -> PartitionBounds {
        let mut bounds = Vec::new();
        let mut owners = vec![None];
        for (owner, lo, hi) in ranges {
            bounds.push(vec![RangeDatum::Value(Datum::Int4(lo))]);
            bounds.push(vec![RangeDatum::Value(Datum::Int4(hi))]);
            owners.push(owner);
            owners.push(None);
        }
        PartitionBounds { parts, default, null: None, keys: vec![int_key()], bounds: Bounds::Range { bounds, owners } }
    }

    #[test]
    fn inner_and_semi_do_not_pair_null_partitions() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let like = PartitionBounds {
            parts: vec![1, 2],
            default: None,
            null: Some(1),
            keys: vec![int_key()],
            bounds: Bounds::List(vec![(Datum::Int4(1), 0)]),
        };
        let side_a = like.side(0, 2, &[0, 1]);
        let side_b = like.side(1, 2, &[0, 1]);

        let inner = like.merge_sides(&env, side_a.clone(), side_b.clone(), false, false)?.expect("inner merges");
        assert_eq!(inner.parts.len(), 1, "INNER/SEMI must not pair NULL partitions");

        let left = like.merge_sides(&env, side_a.clone(), side_b.clone(), true, false)?.expect("left merges");
        assert_eq!(left.parts.len(), 2, "LEFT must pair NULL partitions");

        let right = like.merge_sides(&env, side_a.clone(), side_b.clone(), false, true)?.expect("right merges");
        assert_eq!(right.parts.len(), 2, "RIGHT must pair NULL partitions");

        let full = like.merge_sides(&env, side_a, side_b, true, true)?.expect("full merges");
        assert_eq!(full.parts.len(), 2, "FULL must pair NULL partitions");
        Ok(())
    }

    #[test]
    fn default_partition_trails_non_default_even_with_merged_ranges() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let like = range_bounds(vec![10, 11], vec![(Some(1), 200, 300)], Some(0));
        let default_with_low_range = Part {
            keys: Keys {
                values: Vec::new(),
                ranges: vec![(vec![RangeDatum::Value(Datum::Int4(100))], vec![RangeDatum::Value(Datum::Int4(150))])],
                null: false,
                default: true,
            },
            places: vec![Some(0)],
        };
        let non_default_high = Part {
            keys: Keys {
                values: Vec::new(),
                ranges: vec![(vec![RangeDatum::Value(Datum::Int4(200))], vec![RangeDatum::Value(Datum::Int4(300))])],
                null: false,
                default: false,
            },
            places: vec![Some(1)],
        };
        let side = Side { parts: vec![default_with_low_range, non_default_high], named: Keys::default() };
        let ordered = side.groups(&env, &like)?;
        assert_eq!(ordered, vec![vec![Some(1)], vec![Some(0)]]);
        Ok(())
    }

    #[test]
    fn inner_join_merged_default_sorts_by_matched_range_outer_keeps_default_trailing() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        // a: p0=DEFAULT, p1=[200, 300)
        // b: p0=[100, 150), p1=[200, 300)
        let a_bounds = range_bounds(vec![10, 11], vec![(Some(1), 200, 300)], Some(0));
        let b_bounds = range_bounds(vec![20, 21], vec![(Some(0), 100, 150), (Some(1), 200, 300)], None);
        let side_a = a_bounds.side(0, 2, &[0, 1]);
        let side_b = b_bounds.side(1, 2, &[0, 1]);

        let inner = a_bounds.merge_sides(&env, side_a.clone(), side_b.clone(), false, false)?.expect("inner merges");
        assert_eq!(inner.groups(&env, &a_bounds)?, vec![vec![Some(0), Some(0)], vec![Some(1), Some(1)]]);

        let left = a_bounds.merge_sides(&env, side_a, side_b, true, false)?.expect("left merges");
        assert_eq!(left.groups(&env, &a_bounds)?, vec![vec![Some(1), Some(1)], vec![Some(0), Some(0)]]);
        Ok(())
    }
}
