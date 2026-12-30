use std::cmp::Ordering;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::context::IoCtx;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{io, Datum, TypeEnv, TypeId};

use crate::env::CatalogEnv;
use crate::index_am;
use crate::model::Relation;
use crate::snapshot::CatalogSnapshot;

use super::{
    io_config, key_items, key_orders, no_custom_cmp, value_sql, BoundPositions, CmpFn, KeyItem,
    KeyOrder, PartitionBound, RangeDatum, ResolvedBound,
};

// ---------------------------------------------------------------------------------------------
// Comparisons
// ---------------------------------------------------------------------------------------------

/// `value` as a value of `ty`, a type that its own is binary-coercible to.
fn read_as(value: &Datum, ty: TypeId) -> Datum {
    match (ty.oid, value) {
        (pgarbor_types::oids::INT4, Datum::Oid(v)) => Datum::Int4(*v as i32),
        (pgarbor_types::oids::OID, Datum::Int4(v)) => Datum::Oid(*v as u32),
        _ => value.clone(),
    }
}

/// `a` against `b` as values of key item `i`, in the order of its collation (PG `FunctionCall2Coll`).
pub fn cmp_key(env: &dyn TypeEnv, keys: &[KeyOrder], i: usize, a: &Datum, b: &Datum) -> Result<Ordering> {
    cmp_key_with(env, keys, i, a, b, &mut no_custom_cmp)
}

/// [`cmp_key`] using `cmp` when the key item has a non-default operator class comparison function.
/// PG `FunctionCall2Coll(&partsupfunc[i], partcollation[i], a, b)`.
pub fn cmp_key_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    i: usize,
    a: &Datum,
    b: &Datum,
    cmp: &mut CmpFn<'_>,
) -> Result<Ordering> {
    let text = KeyOrder { ty: TypeId::TEXT, by: TypeId::TEXT, collation: 0, cmp_proc: 0 };
    let key = keys.get(i).copied().unwrap_or(text);
    if key.cmp_proc != 0 {
        if key.by == key.ty {
            return cmp(key.cmp_proc, key.collation, key.by, a, b);
        }
        return cmp(key.cmp_proc, key.collation, key.by, &read_as(a, key.by), &read_as(b, key.by));
    }
    if key.by == key.ty {
        return with_collation(env, key.collation, |env| cmp_datums(env, key.by, a, b));
    }
    with_collation(env, key.collation, |env| cmp_datums(env, key.by, &read_as(a, key.by), &read_as(b, key.by)))
}

fn key_types_only(keys: &[KeyOrder]) -> Vec<TypeId> {
    keys.iter().map(|k| k.ty).collect()
}

/// Compare a range bound value list with a key tuple's prefix: `bound` vs `key` (PG
/// `partition_rbound_datum_cmp`).
fn cmp_bound_key_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    bound: &[RangeDatum],
    key: &[Datum],
    cmp: &mut CmpFn<'_>,
) -> Result<Ordering> {
    for (i, b) in bound.iter().enumerate() {
        let o = match b {
            RangeDatum::MinValue => Ordering::Less,
            RangeDatum::MaxValue => Ordering::Greater,
            RangeDatum::Value(v) => {
                let k = key.get(i).cloned().unwrap_or(Datum::Null);
                cmp_key_with(env, keys, i, v, &k, cmp)?
            }
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    Ok(Ordering::Equal)
}

/// Compare two range bound value lists (MINVALUE < any value < MAXVALUE).
pub fn cmp_bounds(env: &dyn TypeEnv, keys: &[KeyOrder], a: &[RangeDatum], b: &[RangeDatum]) -> Result<Ordering> {
    cmp_bounds_with(env, keys, a, b, &mut no_custom_cmp)
}

/// [`cmp_bounds`] using `cmp` for non-default operator class comparison functions (PG `partition_rbound_cmp`).
pub fn cmp_bounds_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    a: &[RangeDatum],
    b: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Ordering> {
    for i in 0..a.len().max(b.len()) {
        let rank = |d: Option<&RangeDatum>| match d {
            Some(RangeDatum::MinValue) => 0,
            Some(RangeDatum::Value(_)) => 1,
            Some(RangeDatum::MaxValue) | None => 2,
        };
        let (x, y) = (a.get(i), b.get(i));
        let o = match (x, y) {
            (Some(RangeDatum::Value(p)), Some(RangeDatum::Value(q))) => {
                cmp_key_with(env, keys, i, p, q, cmp)?
            }
            _ => rank(x).cmp(&rank(y)),
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
        // After an infinite value the remaining values do not matter.
        if !matches!(x, Some(RangeDatum::Value(_))) {
            break;
        }
    }
    Ok(Ordering::Equal)
}

/// Does `key` (one datum per key item) satisfy `bound`? DEFAULT is never matched here (the caller
/// treats it as "no other partition matched"). `hash` computes the combined row hash.
pub fn bound_accepts(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    bound: &ResolvedBound,
    key: &[Datum],
    row_hash: &mut dyn FnMut() -> Result<u64>,
) -> Result<bool> {
    bound_accepts_with(env, keys, bound, key, row_hash, &mut no_custom_cmp)
}

/// [`bound_accepts`] using `cmp` for non-default operator class comparison functions.
pub fn bound_accepts_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    bound: &ResolvedBound,
    key: &[Datum],
    row_hash: &mut dyn FnMut() -> Result<u64>,
    cmp: &mut CmpFn<'_>,
) -> Result<bool> {
    match bound {
        ResolvedBound::Default => Ok(false),
        ResolvedBound::List(vals) => {
            let k = key.first().cloned().unwrap_or(Datum::Null);
            for v in vals {
                if v.is_null() != k.is_null() {
                    continue;
                }
                if k.is_null() || cmp_key_with(env, keys, 0, v, &k, cmp)? == Ordering::Equal {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ResolvedBound::Range { lower, upper } => {
            if key.iter().any(|d| d.is_null()) {
                return Ok(false);
            }
            Ok(cmp_bound_key_with(env, keys, lower, key, cmp)? != Ordering::Greater
                && cmp_bound_key_with(env, keys, upper, key, cmp)? == Ordering::Greater)
        }
        ResolvedBound::Hash { modulus, remainder } => {
            let h = row_hash()?;
            Ok(*modulus > 0 && h % (*modulus as u64) == *remainder as u64)
        }
    }
}

/// PG `hash_combine64`.
pub fn hash_combine64(a: u64, b: u64) -> u64 {
    a ^ (b
        .wrapping_add(0x49a0_f4dd_15e5_a8e3)
        .wrapping_add(a << 54)
        .wrapping_add(a >> 7))
}

/// Support function of a hash operator class that takes a seed (`HASHEXTENDED_PROC`).
pub const HASH_EXTENDED_PROC: i16 = 2;

/// The function that hashes the values of key item `item`: the extended hash function of its operator class.
pub fn hash_proc(env: &CatalogEnv, item: &KeyItem) -> Option<Oid> {
    index_am::support_proc(env, item.opclass, HASH_EXTENDED_PROC)
}

/// [`hash_proc`] of every key item of the hash partitioned table `rel`, or the error of `RelationBuildPartitionKey` for an
/// operator class without one.
pub fn hash_procs(env: &CatalogEnv, rel: &Relation) -> Result<Vec<Oid>> {
    let proc = |item: &KeyItem| {
        hash_proc(env, item).ok_or_else(|| {
            let class = env.snapshot().user_opclass(item.opclass);
            let name = class.map(|c| c.name.as_str()).unwrap_or_default();
            let input = class.map_or(item.ty.oid, |c| c.input_type);
            let ty = pgarbor_types::names::format_type(env, input, -1).unwrap_or_default();
            PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("operator class \"{name}\" of access method hash is missing support function {HASH_EXTENDED_PROC} for type {ty}"),
            )
        })
    };
    key_items(env, rel).iter().map(proc).collect()
}

/// The extended hash support function (`amprocnum` 2 of the default hash operator class) for
/// values of type `ty`, e.g. `hashint4extended` for int4.
pub fn hash_extended_proc(env: &dyn TypeEnv, ty: Oid) -> Option<Oid> {
    let lookup = |t: Oid| -> Option<Oid> {
        let key = t.to_string();
        let family: Oid = crate::builtin::OPCLASSES.rows.iter().find_map(|r| {
            let method = r.get(1).copied().flatten()?;
            let intype = r.get(6).copied().flatten()?;
            let default = r.get(7).copied().flatten()?;
            if method == "405" && intype == key && default == "t" {
                r.get(5).copied().flatten()?.parse().ok()
            } else {
                None
            }
        })?;
        crate::builtin::ext_rows::AMPROCS
            .iter()
            .find(|(_, f, l, rt, n, _)| *f == family && *l == t && *rt == t && *n == 2)
            .map(|(_, _, _, _, _, p)| *p)
    };
    if let Some(p) = lookup(ty) {
        return Some(p);
    }
    // Binary-coercible fallbacks (varchar/bpchar use the text family; enums use anyenum).
    let info = env.type_info(ty)?;
    if info.basetype != 0 && info.basetype != ty {
        return hash_extended_proc(env, info.basetype);
    }
    match info.category {
        b'S' => lookup(25),
        b'E' => lookup(3500),
        b'A' => lookup(2277),
        _ => None,
    }
}

/// Bound vs bound overlap checks for a new partition (PG `check_new_partition_bound`).
/// `existing` lists `(name, bound)` of the parent's current partitions; `pos` gives error cursors.
pub fn check_new_partition_bound(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    new_name: &str,
    new_bound: &ResolvedBound,
    existing: &[(String, ResolvedBound)],
    pos: &BoundPositions,
) -> Result<()> {
    check_new_partition_bound_with(env, keys, new_name, new_bound, existing, pos, &mut no_custom_cmp)
}

/// [`check_new_partition_bound`] using `cmp` for non-default operator class comparison functions
/// (PG `check_new_partition_bound`).
pub fn check_new_partition_bound_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    new_name: &str,
    new_bound: &ResolvedBound,
    existing: &[(String, ResolvedBound)],
    pos: &BoundPositions,
    cmp: &mut CmpFn<'_>,
) -> Result<()> {
    let overlap = |other: &str, at: Option<u32>| {
        let e = PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("partition \"{new_name}\" would overlap partition \"{other}\""),
        );
        match at {
            Some(p) => e.with_position(p),
            None => e,
        }
    };
    match new_bound {
        ResolvedBound::Default => {
            if let Some((n, _)) = existing.iter().find(|(_, b)| matches!(b, ResolvedBound::Default)) {
                let e = PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("partition \"{new_name}\" conflicts with existing default partition \"{n}\""),
                );
                return Err(match pos.spec {
                    Some(p) => e.with_position(p),
                    None => e,
                });
            }
        }
        ResolvedBound::List(vals) => {
            for (i, v) in vals.iter().enumerate() {
                for (name, b) in existing {
                    if let ResolvedBound::List(other) = b {
                        for o in other {
                            let same = match (v.is_null(), o.is_null()) {
                                (true, true) => true,
                                (false, false) => cmp_key_with(env, keys, 0, v, o, cmp)? == Ordering::Equal,
                                _ => false,
                            };
                            if same {
                                return Err(overlap(name, pos.list.get(i).copied().flatten()));
                            }
                        }
                    }
                }
            }
        }
        ResolvedBound::Range { lower, upper } => {
            if let Some(i) = first_difference_gt_with(env, keys, lower, upper, cmp)? {
                let e = PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("empty range bound specified for partition \"{new_name}\""),
                )
                .with_detail(format!(
                    "Specified lower bound {} is greater than or equal to upper bound {}.",
                    range_text(env, &key_types_only(keys), lower)?,
                    range_text(env, &key_types_only(keys), upper)?
                ));
                return Err(match pos.lower.get(i).copied().flatten() {
                    Some(p) => e.with_position(p),
                    None => e,
                });
            }
            // The existing partition containing the new lower bound, else the next one above it.
            let mut containing: Option<&String> = None;
            let mut next: Option<(&String, &Vec<RangeDatum>)> = None;
            for (name, b) in existing {
                if let ResolvedBound::Range { lower: l2, upper: u2 } = b {
                    if cmp_bounds_with(env, keys, l2, lower, cmp)? != Ordering::Greater
                        && cmp_bounds_with(env, keys, lower, u2, cmp)? == Ordering::Less
                    {
                        containing = Some(name);
                        break;
                    }
                    if cmp_bounds_with(env, keys, l2, lower, cmp)? == Ordering::Greater {
                        let better = match next {
                            None => true,
                            Some((_, nl)) => cmp_bounds_with(env, keys, l2, nl, cmp)? == Ordering::Less,
                        };
                        if better {
                            next = Some((name, l2));
                        }
                    }
                }
            }
            if let Some(name) = containing {
                // PG reports the key where the last comparison of its search of all bounds differed.
                let at = match last_probe_with(env, keys, existing, lower, cmp)? {
                    Some(i) => pos.lower.get(i).copied().flatten(),
                    None => pos.lower.first().copied().flatten(),
                };
                return Err(overlap(name, at));
            }
            if let Some((name, nl)) = next
                && cmp_bounds_with(env, keys, nl, upper, cmp)? == Ordering::Less {
                    let at = match diff_index_with(env, keys, upper, nl, cmp)? {
                        Some(i) => pos.upper.get(i).copied().flatten(),
                        None => pos.upper.first().copied().flatten(),
                    };
                    return Err(overlap(name, at));
                }
        }
        ResolvedBound::Hash { modulus, remainder } => {
            // Every modulus must be a factor of the next larger one.
            let mut others: Vec<(&String, u32, u32)> = existing
                .iter()
                .filter_map(|(n, b)| match b {
                    ResolvedBound::Hash { modulus, remainder } => Some((n, *modulus, *remainder)),
                    _ => None,
                })
                .collect();
            others.sort_by_key(|(_, m, r)| (*m, *r));
            if !others.is_empty() {
                let prev = others.iter().rfind(|(_, m, r)| (*m, *r) <= (*modulus, *remainder));
                match prev {
                    None => {
                        let (n, m, _) = others[0];
                        if m % modulus != 0 {
                            return Err(PgError::new(
                                SqlState::INVALID_OBJECT_DEFINITION,
                                "every hash partition modulus must be a factor of the next larger modulus",
                            )
                            .with_detail(format!(
                                "The new modulus {modulus} is not a factor of {m}, the modulus of existing partition \"{n}\"."
                            )));
                        }
                    }
                    Some((n, m, r)) => {
                        if modulus % m != 0 {
                            return Err(PgError::new(
                                SqlState::INVALID_OBJECT_DEFINITION,
                                "every hash partition modulus must be a factor of the next larger modulus",
                            )
                            .with_detail(format!(
                                "The new modulus {modulus} is not divisible by {m}, the modulus of existing partition \"{n}\"."
                            )));
                        }
                        if let Some((n2, m2, _)) = others.iter().find(|(_, m2, r2)| (*m2, *r2) > (*m, *r))
                            && m2 % modulus != 0 {
                                return Err(PgError::new(
                                    SqlState::INVALID_OBJECT_DEFINITION,
                                    "every hash partition modulus must be a factor of the next larger modulus",
                                )
                                .with_detail(format!(
                                    "The new modulus {modulus} is not a factor of {m2}, the modulus of existing partition \"{n2}\"."
                                )));
                            }
                        let _ = n;
                    }
                }
            }
            for (n, m, r) in &others {
                let small = (*m).min(*modulus);
                if remainder % small == r % small {
                    return Err(overlap(n, pos.bound_keyword));
                }
            }
        }
    }
    Ok(())
}

/// Index of the first column where `a` and `b` differ (None when equal).
/// The first key item at which `probe` differs from the last bound that PG's `partition_range_bsearch` compares it with.
fn last_probe_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    existing: &[(String, ResolvedBound)],
    probe: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Option<usize>> {
    // Each distinct bound, and whether it ends a partition: PG `boundinfo->datums` and `indexes`.
    let mut bounds: Vec<(&[RangeDatum], bool)> = Vec::new();
    for (_, bound) in existing {
        let ResolvedBound::Range { lower, upper } = bound else { continue };
        for (end, is_upper) in [(lower, false), (upper, true)] {
            let mut at = 0;
            let mut seen = false;
            while let Some((other, ends)) = bounds.get_mut(at) {
                match cmp_bounds_with(env, keys, other, end, cmp)? {
                    Ordering::Less => at += 1,
                    order => {
                        seen = order == Ordering::Equal;
                        *ends |= seen && is_upper;
                        break;
                    }
                }
            }
            if !seen {
                bounds.insert(at, (end, is_upper));
            }
        }
    }
    let (mut low, mut high, mut last) = (0, bounds.len(), None);
    while low < high {
        let middle = (low + high - 1) / 2;
        let Some((bound, ends)) = bounds.get(middle) else { break };
        last = diff_index_with(env, keys, bound, probe, cmp)?;
        match cmp_bounds_with(env, keys, bound, probe, cmp)? {
            Ordering::Less => low = middle + 1,
            // The probe is a lower bound: it sorts after an upper bound of the same values.
            Ordering::Equal if *ends => low = middle + 1,
            Ordering::Equal => break,
            Ordering::Greater => high = middle,
        }
    }
    Ok(last)
}

fn diff_index_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    a: &[RangeDatum],
    b: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Option<usize>> {
    for i in 0..a.len().min(b.len()) {
        if cmp_bounds_with(env, keys.get(i..).unwrap_or_default(), &a[i..=i], &b[i..=i], cmp)? != Ordering::Equal {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// For an empty range check: the column index where `lower >= upper` is decided, `None` when
/// lower < upper.
fn first_difference_gt_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    lower: &[RangeDatum],
    upper: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Option<usize>> {
    if cmp_bounds_with(env, keys, lower, upper, cmp)? == Ordering::Less {
        return Ok(None);
    }
    Ok(Some(diff_index_with(env, keys, lower, upper, cmp)?.unwrap_or(0)))
}

/// `(1, MAXVALUE)` style text of a resolved range bound (error details).
pub fn range_text(env: &dyn TypeEnv, types: &[TypeId], vals: &[RangeDatum]) -> Result<String> {
    let cfg = io_config();
    let ctx = IoCtx::new(env, &cfg);
    let mut parts = Vec::with_capacity(vals.len());
    for (i, v) in vals.iter().enumerate() {
        parts.push(match v {
            RangeDatum::MinValue => "MINVALUE".to_string(),
            RangeDatum::MaxValue => "MAXVALUE".to_string(),
            RangeDatum::Value(d) => {
                let ty = types.get(i).copied().unwrap_or(TypeId::TEXT);
                value_sql(ty, &io::output(&ctx, ty, d)?)
            }
        });
    }
    Ok(format!("({})", parts.join(", ")))
}

/// Partitions in PG partition-descriptor order: range by lower bound, list by smallest value
/// (NULL-only partitions after), hash by (modulus, remainder), DEFAULT last. Unparsable bounds
/// keep OID order.
pub fn order_partitions(snap: &CatalogSnapshot, parent: &Relation, children: Vec<Oid>) -> Vec<Oid> {
    order_partitions_with(snap, parent, children, &mut no_custom_cmp)
}

/// [`order_partitions`] using `cmp` for non-default operator class comparison functions.
/// If a comparison fails (e.g., no executor callback for a user-defined opclass), falls back to OID order.
pub fn order_partitions_with(
    snap: &CatalogSnapshot,
    parent: &Relation,
    children: Vec<Oid>,
    cmp: &mut CmpFn<'_>,
) -> Vec<Oid> {
    let env = crate::env::CatalogEnv::with_default_path(snap.clone());
    let keys = key_orders(&env, parent);
    let types = key_types_only(&keys);
    let mut items: Vec<(Oid, ResolvedBound)> = Vec::with_capacity(children.len());
    for c in &children {
        let Some((_, text)) = snap.relation(*c).and_then(|r| r.partition_of.clone()) else { return children };
        let Ok(b) = PartitionBound::parse(&text) else { return children };
        let Ok(rb) = b.resolve(&env, &types) else { return children };
        items.push((*c, rb));
    }
    let rank = |b: &ResolvedBound| match b {
        ResolvedBound::Default => 3,
        ResolvedBound::List(v) if v.iter().all(|d| d.is_null()) => 2,
        _ => 1,
    };
    let mut first = |b: &ResolvedBound| -> Option<Datum> {
        match b {
            ResolvedBound::List(v) => {
                let mut best: Option<Datum> = None;
                for d in v.iter().filter(|d| !d.is_null()) {
                    let better = match &best {
                        None => true,
                        Some(cur) => {
                            cmp_key_with(&env, &keys, 0, d, cur, cmp).ok() == Some(Ordering::Less)
                        }
                    };
                    if better {
                        best = Some(d.clone());
                    }
                }
                best
            }
            _ => None,
        }
    };
    let firsts: Vec<Option<Datum>> = items.iter().map(|(_, b)| first(b)).collect();
    let mut indexed: Vec<(usize, Oid, ResolvedBound)> = items
        .into_iter()
        .enumerate()
        .map(|(idx, (o, b))| (idx, o, b))
        .collect();
    indexed.sort_by(|(ai, ao, a), (bi, bo, b)| {
        let r = rank(a).cmp(&rank(b));
        if r != Ordering::Equal {
            return r;
        }
        let o = match (a, b) {
            (ResolvedBound::Range { lower: la, .. }, ResolvedBound::Range { lower: lb, .. }) => {
                cmp_bounds_with(&env, &keys, la, lb, cmp).unwrap_or(Ordering::Equal)
            }
            (ResolvedBound::List(_), ResolvedBound::List(_)) => match (firsts.get(*ai).and_then(Option::as_ref), firsts.get(*bi).and_then(Option::as_ref)) {
                (Some(x), Some(y)) => {
                    cmp_key_with(&env, &keys, 0, x, y, cmp).unwrap_or(Ordering::Equal)
                }
                _ => Ordering::Equal,
            },
            (ResolvedBound::Hash { modulus: ma, remainder: ra }, ResolvedBound::Hash { modulus: mb, remainder: rb }) => {
                (ma, ra).cmp(&(mb, rb))
            }
            _ => Ordering::Equal,
        };
        o.then(ao.cmp(bo))
    });
    indexed.into_iter().map(|(_, o, _)| o).collect()
}
