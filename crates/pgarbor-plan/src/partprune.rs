//! Which partitions of a table can have rows with given keys (PG `partprune.c` `get_matching_partitions`,
//! `partbounds.c`). The planner asks with the constants of a query, the executor with values it knows when it runs:
//! both follow the same [`PruneStep`]s over the same [`PartitionBounds`].
mod merge;
pub(crate) use merge::Side;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{self, PartitionBound, RangeDatum, ResolvedBound};
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

/// Strategies of btree operator classes. Hash classes only have equality.
pub const LESS: i16 = 1;
pub const LESS_EQUAL: i16 = 2;
pub const EQUAL: i16 = 3;
pub const GREATER_EQUAL: i16 = 4;
pub const GREATER: i16 = 5;

/// One value that a step compares with a key column.
#[derive(Clone, Debug, PartialEq)]
pub struct PruneValue {
    pub expr: BoundExpr,
    /// Support function to use: the comparison of the key's type with that of `expr`, or the function that hashes
    /// `expr`. 0 is the comparison of two values of the key's own type.
    pub proc: Oid,
}

/// What the executor needs to leave out subplans of an `Append` over a partitioned table (PG `PartitionPruneInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct PruneTree {
    pub bounds: std::sync::Arc<PartitionBounds>,
    /// Run once, when the plan starts: what they leave out is not part of the running plan.
    pub start: Vec<PruneStep>,
    /// Run at every start of the scan: what they leave out is not executed.
    pub scan: Vec<PruneStep>,
    /// Each partition the plan reads: its place in [`PartitionBounds::parts`] and what reads it.
    pub members: Vec<(usize, PruneMember)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PruneMember {
    /// The child of the `Append` with this number.
    Child(usize),
    /// A partitioned partition: its own partitions are children of the same `Append`.
    Below(Box<PruneTree>),
}

impl PruneTree {
    pub fn each_expr_mut(&mut self, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
        for step in self.start.iter_mut().chain(self.scan.iter_mut()) {
            for e in step.exprs_mut() {
                f(e)?;
            }
        }
        for (_, member) in &mut self.members {
            if let PruneMember::Below(tree) = member {
                tree.each_expr_mut(f)?;
            }
        }
        Ok(())
    }

    pub fn exprs<'a>(&'a self, out: &mut Vec<&'a BoundExpr>) {
        out.extend(self.start.iter().chain(&self.scan).flat_map(PruneStep::exprs));
        for (_, member) in &self.members {
            if let PruneMember::Below(tree) = member {
                tree.exprs(out);
            }
        }
    }

    /// Whether any level has steps of the given kind.
    /// The sub-plans without a test expression (init plans and correlated sub-plans) that the steps read.
    pub(crate) fn init_plans(&self, out: &mut Vec<u32>) {
        for e in self.start.iter().chain(&self.scan).flat_map(PruneStep::exprs) {
            e.walk(&mut |x| {
                if let ExprKind::SubPlan(sp) = &x.kind {
                    if sp.test.is_none() {
                        out.push(sp.plan_id);
                    }
                }
                true
            });
        }
        for (_, member) in &self.members {
            if let PruneMember::Below(tree) = member {
                tree.init_plans(out);
            }
        }
    }

    pub fn any_steps(&self, start: bool) -> bool {
        let own = if start { &self.start } else { &self.scan };
        !own.is_empty() || self.members.iter().any(|(_, m)| matches!(m, PruneMember::Below(t) if t.any_steps(start)))
    }

    /// The children that can have rows, by the start steps or else the scan steps.
    pub fn matching(&self, env: &CatalogEnv, start: bool, calls: &mut dyn PruneCalls, out: &mut BTreeSet<usize>) -> Result<()> {
        let steps = if start { &self.start } else { &self.scan };
        let found = if steps.is_empty() { None } else { Some(self.bounds.matching(env, steps, calls)?) };
        for (place, member) in &self.members {
            if found.as_ref().is_some_and(|f| !f.contains(place)) {
                continue;
            }
            match member {
                PruneMember::Child(i) => {
                    out.insert(*i);
                }
                PruneMember::Below(tree) => tree.matching(env, start, calls, out)?,
            }
        }
        Ok(())
    }

    /// The `count` children of the node are read from the last to the first.
    pub(crate) fn reverse(&mut self, count: usize) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => *at = count.saturating_sub(*at + 1),
                PruneMember::Below(tree) => tree.reverse(count),
            }
        }
    }

    /// Put in place of each child what `by` has for it.
    pub(crate) fn replace_children(&mut self, by: &[PruneMember]) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => {
                    if let Some(new) = by.get(*at) {
                        *member = new.clone();
                    }
                }
                PruneMember::Below(tree) => tree.replace_children(by),
            }
        }
    }

    /// The children that are read through this level and those below.
    pub(crate) fn children(&self, out: &mut Vec<usize>) {
        for (_, member) in &self.members {
            match member {
                PruneMember::Child(at) => out.push(*at),
                PruneMember::Below(tree) => tree.children(out),
            }
        }
    }

    /// The tree for the children of a node of which `at` gives the place for each one numbered here, and whether that child
    /// stands for several of them. One without a place is not read.
    pub(crate) fn placed(&self, at: &dyn Fn(usize) -> Option<(usize, bool)>) -> PruneTree {
        let mut members = Vec::with_capacity(self.members.len());
        for (place, member) in &self.members {
            let member = match member {
                PruneMember::Child(i) => at(*i).map(|(to, _)| PruneMember::Child(to)),
                PruneMember::Below(tree) => {
                    let mut read = Vec::new();
                    tree.children(&mut read);
                    let to: BTreeSet<(usize, bool)> = read.iter().filter_map(|i| at(*i)).collect();
                    match (to.len(), to.first()) {
                        (0, _) => None,
                        (1, Some((to, true))) => Some(PruneMember::Child(*to)),
                        _ => Some(PruneMember::Below(Box::new(tree.placed(at)))),
                    }
                }
            };
            members.extend(member.map(|m| (*place, m)));
        }
        PruneTree { bounds: self.bounds.clone(), start: self.start.clone(), scan: self.scan.clone(), members }
    }

    /// Change the number of every child.
    pub(crate) fn renumber(&mut self, to: &dyn Fn(usize) -> usize) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => *at = to(*at),
                PruneMember::Below(tree) => tree.renumber(to),
            }
        }
    }

    /// Make one child of the node of each run of `counts` children, numbered in their order. Gives, for the runs of
    /// several, the tree of the node of their own.
    pub(crate) fn group(&mut self, counts: &[usize]) -> Vec<Option<Box<PruneTree>>> {
        let mut runs = Vec::with_capacity(counts.len());
        let mut place = Vec::new();
        let mut next = 0;
        let mut start = 0;
        for &count in counts {
            runs.push((start, count, next));
            place.extend(std::iter::repeat_n(next, count));
            start += count;
            next += usize::from(count > 0);
        }
        let mut own: Vec<Option<Box<PruneTree>>> = counts.iter().map(|_| None).collect();
        for (_, member) in &mut self.members {
            let mut read = Vec::new();
            match member {
                PruneMember::Child(at) => read.push(*at),
                PruneMember::Below(tree) => tree.children(&mut read),
            }
            let Some(first) = read.iter().copied().min() else { continue };
            let run = runs.iter().position(|(start, count, _)| (*start..start + count).contains(&first));
            let Some((run, &(start, count, to))) = run.and_then(|r| Some((r, runs.get(r)?))) else { continue };
            match member {
                PruneMember::Below(tree) if count > 1 => {
                    let mut tree = tree.clone();
                    tree.renumber(&|at| at - start.min(at));
                    if let Some(slot) = own.get_mut(run) {
                        *slot = Some(tree);
                    }
                    *member = PruneMember::Child(to);
                }
                PruneMember::Below(tree) => tree.renumber(&|at| place.get(at).copied().unwrap_or(at)),
                PruneMember::Child(at) => *at = to,
            }
        }
        own
    }

    /// Number the children from `by` on: they come after those of others.
    pub(crate) fn shift(&mut self, by: usize) {
        for (_, member) in &mut self.members {
            match member {
                PruneMember::Child(at) => *at += by,
                PruneMember::Below(tree) => tree.shift(by),
            }
        }
    }

    /// Number the children that stay and forget the others, and the start steps too.
    pub fn keep(&mut self, kept: &BTreeSet<usize>) {
        self.keep_with(kept, true);
    }

    /// `keep` for a pass in which some value was not known yet: the start steps stay for the executor, which
    /// runs them when the plan starts.
    pub fn keep_undecided(&mut self, kept: &BTreeSet<usize>) {
        self.keep_with(kept, false);
    }

    fn keep_with(&mut self, kept: &BTreeSet<usize>, forget_start: bool) {
        if forget_start {
            self.start.clear();
        }
        self.members.retain_mut(|(_, member)| match member {
            PruneMember::Child(i) => {
                let at = kept.range(..*i).count();
                let stays = kept.contains(i);
                *i = at;
                stays
            }
            PruneMember::Below(tree) => {
                tree.keep_with(kept, forget_start);
                true
            }
        });
    }
}

/// One step of finding partitions. The result of the last one counts.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum PruneStep {
    /// The partitions with keys that compare like this with `values`, which belong to the first key columns, in order.
    /// Those in `nulls` (hash partitions) are NULL and have no value.
    Compare {
        /// `None` is `<>`, or no comparison at all if there are no values: all keys that are not NULL.
        strategy: Option<i16>,
        values: Vec<PruneValue>,
        nulls: Vec<usize>,
    },
    /// The partitions that any or all of these earlier steps found. None at all stand for every partition.
    Combine { any: bool, of: Vec<usize> },
}

impl PruneStep {
    pub fn exprs(&self) -> impl Iterator<Item = &BoundExpr> {
        let values: &[PruneValue] = match self {
            PruneStep::Compare { values, .. } => values,
            PruneStep::Combine { .. } => &[],
        };
        values.iter().map(|v| &v.expr)
    }
    pub fn exprs_mut(&mut self) -> impl Iterator<Item = &mut BoundExpr> {
        let values: &mut [PruneValue] = match self {
            PruneStep::Compare { values, .. } => values,
            PruneStep::Combine { .. } => &mut [],
        };
        values.iter_mut().map(|v| &mut v.expr)
    }
}

/// How a step gets at values and support functions.
pub trait PruneCalls {
    /// The value of `e`, or `None` when it cannot be known yet (a stable function of a parameter, at planning time).
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>>;
    /// Call support function `proc`, which takes no NULL. Returns `Ok(None)` when it cannot be evaluated yet.
    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>>;
    /// Whether a value was unknown in this pass, so that the start steps have to stay for the executor.
    fn left_unknown(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Bounds {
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
    null: Option<usize>,
    keys: Vec<partition::KeyOrder>,
    bounds: Bounds,
}

/// Which partition has each remainder. PostgreSQL keeps an entry per remainder of the greatest modulus and refuses a
/// modulus that makes that array too large; this holds one per partition, whatever the moduli.
#[derive(Clone, Debug, Default, PartialEq)]
struct HashBounds {
    greatest: usize,
    /// The place in `parts` of the partition of (modulus, remainder).
    parts: BTreeMap<(usize, usize), usize>,
    moduli: BTreeSet<usize>,
}

impl HashBounds {
    fn add(&mut self, modulus: usize, remainder: usize, part: usize) {
        self.greatest = self.greatest.max(modulus);
        self.moduli.insert(modulus);
        self.parts.insert((modulus, remainder), part);
    }

    /// The partition of a remainder of the greatest modulus.
    fn owner(&self, remainder: usize) -> Option<usize> {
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
                    if let ResolvedBound::List(list) = bound {
                        if list.iter().any(Datum::is_null) {
                            null = Some(i);
                        }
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
                        if let Some(last) = bounds.last() {
                            if partition::cmp_bounds(env, &keys, last, &bound)? == Ordering::Equal {
                                continue;
                            }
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

#[cfg(test)]
mod prune_tree_tests {
    use super::*;

    fn bounds() -> std::sync::Arc<PartitionBounds> {
        std::sync::Arc::new(PartitionBounds { parts: Vec::new(), default: None, null: None, keys: Vec::new(), bounds: Bounds::Hash(HashBounds::default()) })
    }

    /// PostgreSQL's `Subplans Removed`: the children that stay are numbered anew, at every level.
    #[test]
    fn keeping_children_renumbers_them() {
        let tree = |members| PruneTree { bounds: bounds(), start: Vec::new(), scan: Vec::new(), members };
        let below = tree(vec![(0, PruneMember::Child(1)), (1, PruneMember::Child(2))]);
        let mut top = tree(vec![(0, PruneMember::Child(0)), (1, PruneMember::Below(Box::new(below))), (2, PruneMember::Child(3))]);
        top.keep(&BTreeSet::from([2, 3]));
        let below = tree(vec![(1, PruneMember::Child(0))]);
        assert_eq!(top, tree(vec![(1, PruneMember::Below(Box::new(below))), (2, PruneMember::Child(1))]));
    }

    /// The bounds of a hash partitioned table take room for its partitions, not for their moduli.
    #[test]
    fn hash_bounds_hold_one_entry_per_partition() {
        let mut hash = HashBounds::default();
        hash.add(2, 1, 0);
        hash.add(1 << 30, 4, 1);
        assert_eq!((hash.greatest, hash.parts.len()), (1 << 30, 2));
        assert_eq!([3, 4, 6, (1 << 30) - 1].map(|r| hash.owner(r)), [Some(0), Some(1), None, Some(0)]);
    }
}
