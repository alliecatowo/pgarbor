//! The `pg_node_tree` columns of user objects: what each holds, and which object a tree given back to
//! `pg_get_expr` came from. Our stored form is SQL text, so the tree is made when the column is read.
use crate::env::CatalogEnv;
use crate::model::{Function, Relation, TypeDef};
use crate::partition::{key_types, PartitionBound, RangeDatum, ResolvedBound};
use crate::printer::TextOwner;
use pgarbor_common::{Oid, Result};
use pgarbor_types::{Datum, IoConfig, TypeId};

/// `relpartbound` as a `{PARTITIONBOUNDSPEC ...}`; `None` when a value has no tree form.
pub fn partition_bound(env: &CatalogEnv, parent: &Relation, text: &str) -> Option<String> {
    let bound = PartitionBound::parse(text).ok()?;
    let key = parent.partition_key.as_ref()?;
    let types = key_types(parent);
    // The collation of key item `i`: the column's, or the one recorded for an expression.
    let collation = |i: usize| -> Oid {
        match key.columns.get(i) {
            Some(a) if *a > 0 => parent.column(*a).map_or(0, |c| c.collation),
            _ => {
                let nth = key.columns.iter().take(i).filter(|a| **a == 0).count();
                key.expr_collations.get(nth).copied().unwrap_or(0)
            }
        }
    };
    let constant = |i: usize, v: &Datum| env.const_node(v, *types.get(i)?, collation(i));
    let (mut default, mut modulus, mut remainder) = (false, 0, 0);
    let (mut listed, mut lower, mut upper) = ("<>".to_string(), "<>".to_string(), "<>".to_string());
    let list = |items: Vec<String>| format!("({})", items.join(" "));
    match bound.resolve(env, &types).ok()? {
        ResolvedBound::Default => default = true,
        ResolvedBound::Hash { modulus: m, remainder: r } => (modulus, remainder) = (m, r),
        ResolvedBound::List(values) => {
            listed = list(values.iter().map(|v| constant(0, v)).collect::<Option<_>>()?);
        }
        ResolvedBound::Range { lower: low, upper: high } => {
            let side = |values: &[RangeDatum]| -> Option<String> {
                let items = values.iter().enumerate().map(|(i, v)| {
                    let (kind, value) = match v {
                        RangeDatum::MinValue => (-1, "<>".to_string()),
                        RangeDatum::MaxValue => (1, "<>".to_string()),
                        RangeDatum::Value(v) => (0, constant(i, v)?),
                    };
                    Some(format!("{{PARTITIONRANGEDATUM :kind {kind} :value {value} :location -1}}"))
                });
                Some(list(items.collect::<Option<_>>()?))
            };
            (lower, upper) = (side(&low)?, side(&high)?);
        }
    }
    // A default partition keeps the strategy of its parent.
    let strategy = char::from(key.strategy);
    Some(format!(
        "{{PARTITIONBOUNDSPEC :strategy {strategy} :is_default {default} :modulus {modulus} :remainder {remainder} \
         :listdatums {listed} :lowerdatums {lower} :upperdatums {upper} :location -1}}"
    ))
}

/// The defaults of `f`'s parameters, as `proargdefaults` holds them.
pub fn argument_defaults<'f>(f: &'f Function) -> Vec<(TextOwner<'f>, &'f crate::StoredExpr, Option<TypeId>)> {
    let items = f.args.iter().filter_map(|a| {
        Some((TextOwner::Argument(a.type_oid), a.default.as_ref()?, Some(TypeId::of(a.type_oid))))
    });
    items.collect()
}

/// The text `pg_get_expr` prints for `tree`, a value of a `pg_node_tree` column about relation `rel`
/// (0: about no relation). `None` when no object has that tree.
pub fn source_of(env: &CatalogEnv, rel: Oid, tree: &str, io: &IoConfig) -> Result<Option<String>> {
    let snap = env.snapshot();
    let one = |owner: TextOwner<'_>, stored: &crate::StoredExpr, target: Option<TypeId>| {
        (env.tree_stored(owner, stored, target) == tree).then(|| env.list_stored(owner, stored).into_owned())
    };
    let many = |items: &[(TextOwner<'_>, &crate::StoredExpr, Option<TypeId>)]| {
        if items.is_empty() {
            return None;
        }
        let (made, shown) = env.tree_list(items);
        (made == tree).then_some(shown)
    };
    if rel == 0 {
        for t in snap.data().types.values() {
            if let TypeDef::Domain { base, default: Some(e), .. } = &t.def {
                if let Some(found) = one(TextOwner::Constant, e, Some(base.clone())) {
                    return Ok(Some(found));
                }
            }
        }
        for c in snap.data().constraints.values().filter(|c| c.is_domain_constraint()) {
            if let Some(found) = c.check.as_ref().and_then(|e| one(c.text_owner(), e, None)) {
                return Ok(Some(found));
            }
        }
        return Ok(snap.data().functions.values().find_map(|f| many(&argument_defaults(f))));
    }
    let Some(r) = snap.relation(rel) else { return Ok(None) };
    let over = TextOwner::Relation(rel);
    if let Some((parent, text)) = &r.partition_of {
        if let Some(parent) = snap.relation(*parent) {
            if partition_bound(env, parent, text).as_deref() == Some(tree) {
                return Ok(Some(PartitionBound::parse(text)?.to_sql_in(env, &key_types(parent), io)));
            }
        }
    }
    for c in &r.columns {
        if let Some(found) = c.default.as_ref().and_then(|d| one(over, &d.expr, Some(c.type_id))) {
            return Ok(Some(found));
        }
    }
    for c in snap.data().constraints.values().filter(|c| c.table == rel) {
        if let Some(found) = c.check.as_ref().and_then(|e| one(c.text_owner(), e, None)) {
            return Ok(Some(found));
        }
    }
    for idx in snap.data().indexes.values().filter(|i| i.table == rel) {
        let keys: Vec<_> = idx.keys.iter().filter_map(|k| Some((over, k.expr.as_ref()?, None))).collect();
        if let Some(found) = many(&keys).or_else(|| idx.predicate.as_ref().and_then(|e| one(over, e, None))) {
            return Ok(Some(found));
        }
    }
    if let Some(key) = &r.partition_key {
        let items: Vec<_> = key.exprs.iter().map(|e| (over, e, None)).collect();
        if let Some(found) = many(&items) {
            return Ok(Some(found));
        }
    }
    for p in &r.policies {
        for e in [&p.using, &p.with_check].into_iter().flatten() {
            if let Some(found) = one(over, e, None) {
                return Ok(Some(found));
            }
        }
    }
    for t in snap.data().triggers.values().filter(|t| t.relation == rel) {
        if let Some(found) = t.when.as_ref().and_then(|e| one(TextOwner::Trigger(rel), e, None)) {
            return Ok(Some(found));
        }
    }
    for q in r.rules.iter().filter_map(|rule| rule.qual.as_ref()) {
        let stored = crate::StoredExpr { sql: q.clone(), ..crate::StoredExpr::default() };
        if let Some(found) = one(TextOwner::Trigger(rel), &stored, None) {
            return Ok(Some(found));
        }
    }
    for s in snap.data().statistics_objects().filter(|s| s.relation == rel) {
        let items: Vec<_> = s.exprs.iter().map(|e| (over, e, None)).collect();
        if let Some(found) = many(&items) {
            return Ok(Some(found));
        }
    }
    for member in snap.publication_rels().into_iter().filter(|m| m.relid == rel) {
        if let Some(found) = member.qual.as_ref().and_then(|e| one(over, e, None)) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}
