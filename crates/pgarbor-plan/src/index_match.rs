//! Value coercion, range construction, and qual-to-index matching (`build_match`).
use pgarbor_catalog::index_am::{self, builtin_opclass, KeyRule};
use pgarbor_catalog::model::{IndexKey, IndexMethod};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{
    BoolExpr, BoolOp, BoundExpr, CaseArm, CaseExpr, CastExpr, CoercionForm, ExprKind, OpExpr,
    OpRef, RowCompare, RowCompareKind,
};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::array::subscript::construct;
use pgarbor_types::cast::{plan_cast, CastPlan, CastStep};
use pgarbor_types::catalog_data::{CastContext, Volatility};
use pgarbor_types::datum::Inet;
use pgarbor_types::registry::{array_type_of, element_type_of};
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};

use super::index_classify::{
    builtin_op, classify, family, key_cmp, op_ref, or_equal, prefix_bounds, prefix_cond,
    prefix_upper_bound, scan_column, strip_collate, Family, PrefixBounds,
};
use super::index_types::{
    Cmp, IndexMatch, KeyIdentity, KeyOf, MatchedQual, QualInfo, PATTERN_OPCLASSES,
};
use crate::bitmap::{commuted as commuted_op, key_expr};
use crate::context::PlannerState;
use crate::plan::{IndexBounds, KeyEq, RangeEnd, ScanDirection, SortKeySpec, TableRef};
use crate::proof::implied;
use crate::simplify::split_conjuncts;

/// Wrap `value` in a cast node to `target` (typmod -1: the key's own storage type).
fn cast_node(value: &BoundExpr, plan: CastPlan) -> BoundExpr {
    let ty = plan.to;
    BoundExpr::new(
        ExprKind::Cast(Box::new(CastExpr { arg: value.clone(), plan, form: CoercionForm::Implicit })),
        ty,
    )
}

/// Integer value of an integer constant.
fn int_const(e: &BoundExpr) -> Option<i64> {
    match &e.kind {
        ExprKind::Const(Datum::Int2(v)) => Some(i64::from(*v)),
        ExprKind::Const(Datum::Int4(v)) => Some(i64::from(*v)),
        ExprKind::Const(Datum::Int8(v)) => Some(*v),
        _ => None,
    }
}

pub(super) fn is_integer(oid: Oid) -> bool {
    matches!(oid, oids::INT2 | oids::INT4 | oids::INT8)
}

/// A constant array of integers as one of the key's integer type, without the values the key cannot hold, which no
/// row equals. Any other array is returned as it is.
pub(super) fn resized_array(env: &CatalogEnv, value: &BoundExpr, key: Oid) -> Option<BoundExpr> {
    let ExprKind::Const(Datum::Array(a)) = &value.kind else { return Some(value.clone()) };
    let elem = element_type_of(env, value.ty.oid)?;
    // A `text` longer than NAMEDATALEN - 1 (63 bytes) cannot equal any `name`; drop it so `assign_cast`
    // in the executor cannot truncate it into a false match.
    if key == oids::NAME && matches!(elem, oids::TEXT | oids::VARCHAR) {
        if a.items.iter().all(|d| matches!(d, Datum::Null) || matches!(d, Datum::Text(s) if s.len() <= 63)) {
            return Some(value.clone());
        }
        let items: Vec<Datum> = a
            .items
            .iter()
            .map(|d| match d {
                Datum::Null => Some(Some(Datum::Null)),
                Datum::Text(s) if s.len() <= 63 => Some(Some(d.clone())),
                Datum::Text(_) => Some(None),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        return Some(BoundExpr::constant(Datum::Array(Box::new(construct(elem, items, false).ok()?)), value.ty));
    }
    if !is_integer(key) || elem == key {
        return Some(value.clone());
    }
    let resize = |d: &Datum| {
        let v = match d {
            Datum::Null => return Some(Some(Datum::Null)),
            Datum::Int2(v) => i64::from(*v),
            Datum::Int4(v) => i64::from(*v),
            Datum::Int8(v) => *v,
            _ => return None,
        };
        Some(match key {
            oids::INT2 => i16::try_from(v).ok().map(Datum::Int2),
            oids::INT4 => i32::try_from(v).ok().map(Datum::Int4),
            _ => Some(Datum::Int8(v)),
        })
    };
    let items = a.items.iter().map(resize).collect::<Option<Vec<_>>>()?.into_iter().flatten().collect();
    let ty = TypeId::of(array_type_of(env, key)?);
    Some(BoundExpr::constant(Datum::Array(Box::new(construct(key, items, false).ok()?)), ty))
}

/// Whether integer `v` is representable in the integer type `oid`.
fn fits(v: i64, oid: Oid) -> bool {
    match oid {
        oids::INT2 => i16::try_from(v).is_ok(),
        oids::INT4 => i32::try_from(v).is_ok(),
        _ => true,
    }
}

/// The value as the index key type. Same type: unchanged. Same family: a cast in the implicit
/// direction (which cannot fail), or an assignment cast of an integer constant that fits the key
/// type. `None` when the comparison cannot be turned into a key bound with identical semantics.
pub(crate) fn coerce_value(env: &CatalogEnv, value: &BoundExpr, key_ty: TypeId) -> Option<BoundExpr> {
    let from = value.ty;
    if from.oid == key_ty.oid {
        return Some(value.clone());
    }
    // The class of `name` compares it with text as well, and both are stored alike.
    if key_ty.oid == oids::NAME && matches!(from.oid, oids::TEXT | oids::VARCHAR) {
        return Some(value.clone());
    }
    // `record_ops` compares values of any two composite types using each datum's own descriptor.
    if env.type_info(from.oid).is_some_and(|t| t.is_composite())
        && env.type_info(key_ty.oid).is_some_and(|t| t.is_composite())
    {
        return Some(value.clone());
    }
    let fam = family(from.oid)?;
    if family(key_ty.oid)? != fam {
        return None;
    }
    // bpchar values compare as text after trailing blanks are dropped; only text-like keys take that path.
    if fam == Family::Text && !matches!(key_ty.oid, oids::TEXT | oids::VARCHAR) {
        return None;
    }
    let target = TypeId::of(key_ty.oid);
    if let Ok(plan) = plan_cast(env, from, target, CastContext::Implicit) {
        return Some(cast_node(value, plan));
    }
    if fam == Family::Int
        && let Some(v) = int_const(value)
            && fits(v, key_ty.oid)
                && let Ok(plan) = plan_cast(env, from, target, CastContext::Assignment) {
                    return Some(cast_node(value, plan));
                }
    None
}

/// A wider integer value that an equality searches a narrower key for: a value outside the key's range is equal to no
/// entry, and neither is null.
fn narrowed(env: &CatalogEnv, value: &BoundExpr, key_ty: TypeId) -> Option<BoundExpr> {
    let (min, max) = match key_ty.oid {
        oids::INT2 => (i64::from(i16::MIN), i64::from(i16::MAX)),
        oids::INT4 => (i64::from(i32::MIN), i64::from(i32::MAX)),
        _ => return None,
    };
    let from = value.ty;
    if family(from.oid)? != Family::Int {
        return None;
    }
    let bound = |v: i64| match from.oid {
        oids::INT8 => Some(BoundExpr::constant(Datum::Int8(v), from)),
        oids::INT4 => Some(BoundExpr::constant(Datum::Int4(i32::try_from(v).ok()?), from)),
        _ => None,
    };
    let compare = |name: &str, limit: BoundExpr| {
        let op = builtin_op(name, from.oid)?;
        Some(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![value.clone(), limit] })), TypeId::BOOL))
    };
    let within = BoundExpr::new(
        ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![compare(">=", bound(min)?)?, compare("<=", bound(max)?)?] })),
        TypeId::BOOL,
    );
    let target = TypeId::of(key_ty.oid);
    let cast = cast_node(value, plan_cast(env, from, target, CastContext::Assignment).ok()?);
    let case = CaseExpr { arg: None, arms: vec![CaseArm { cond: within, result: cast }], default: Some(Box::new(BoundExpr::null(target))) };
    Some(BoundExpr::new(ExprKind::Case(Box::new(case)), target))
}

/// Bound value of a range condition (a NULL bound never yields a range).
fn range_value(env: &CatalogEnv, q: &QualInfo) -> Option<BoundExpr> {
    if q.value.is_null_const() {
        return None;
    }
    coerce_value(env, &q.value, q.key_ty)
}

/// What a btree index offers one particular scan.
pub(super) struct Usable {
    /// The leading key columns that can be matched: the bound expression for an expression key,
    /// `None` for a plain column.
    pub(super) exprs: Vec<Option<BoundExpr>>,
    /// Conjuncts of the partial index predicate (empty for a full index).
    pub(super) predicate: Vec<BoundExpr>,
}

/// Whether `idx` can serve a scan of `table_oid` filtered by `quals`: a valid btree whose partial
/// predicate, if any, the quals imply.
pub(super) fn index_usable(
    st: &mut PlannerState,
    idx: &Index,
    table_oid: Oid,
    rt: u32,
    quals: &[BoundExpr],
) -> Result<Option<Usable>> {
    if idx.table != table_oid || !idx.valid || idx.method != IndexMethod::Btree || idx.stale_keys(st.ctx.env).is_some() {
        return Ok(None);
    }
    let mut predicate = Vec::new();
    if let Some(stored) = &idx.predicate {
        let Some(bound) = key_expr(st, stored, table_oid, rt)? else { return Ok(None) };
        predicate = split_conjuncts(bound);
        if !predicate.iter().all(|p| implied(st.ctx.env, quals, p)) {
            return Ok(None);
        }
    }
    let mut exprs = Vec::new();
    for key in idx.key_columns() {
        match (key.column, &key.expr) {
            (Some(_), _) => exprs.push(None),
            (None, Some(stored)) => match key_expr(st, stored, table_oid, rt)? {
                Some(e) => exprs.push(Some(e)),
                None => break,
            },
            (None, None) => break,
        }
    }
    Ok((!exprs.is_empty()).then_some(Usable { exprs, predicate }))
}

/// What an index condition means for the range of the index that is read.
enum Test {
    Equal(KeyEq),
    Lower(RangeEnd),
    Upper(RangeEnd),
    NotNull,
}

/// What `q`, which compares as `cmp` in the operator class of `key`, means for the range; `None` when its value
/// cannot be compared with the entries.
fn range_test(env: &CatalogEnv, cmp: Cmp, q: &QualInfo, key: &IndexKey) -> Option<Test> {
    // The value of a member that a user added is read as the key's type (`added_member_cmp`).
    let added = (q.cmp.is_none() && builtin_opclass(key.opclass).is_some()).then(|| {
        let mut read = q.clone();
        let steps = vec![CastStep::Relabel];
        read.value = cast_node(&q.value, CastPlan { from: q.value.ty, to: q.key_ty, context: CastContext::Explicit, steps });
        read
    });
    let q = added.as_ref().unwrap_or(q);
    let end = |inclusive| range_value(env, q).map(|value| RangeEnd { value, inclusive });
    Some(match cmp {
        Cmp::Eq => Test::Equal(KeyEq::Value(coerce_value(env, &q.value, q.key_ty).or_else(|| narrowed(env, &q.value, q.key_ty))?)),
        Cmp::AnyEq => {
            let family = env.opclass_info(key.opclass)?.family;
            let known = env.family_operators(family).iter().any(|m| m.operator == q.op && m.strategy == 3 && m.purpose == b's');
            let values = if known { resized_array(env, &q.value, q.key_ty.oid)? } else { return None };
            Test::Equal(KeyEq::AnyOf(values))
        }
        Cmp::IsNull => Test::Equal(KeyEq::IsNull),
        Cmp::NotNull => Test::NotNull,
        Cmp::Gt => Test::Lower(end(false)?),
        Cmp::Ge => Test::Lower(end(true)?),
        Cmp::Lt => Test::Upper(end(false)?),
        Cmp::Le => Test::Upper(end(true)?),
    })
}

/// The conditions on `key` that a pattern with a fixed prefix implies.
fn prefix_tests(p: &PrefixBounds, key: &IndexKey) -> Vec<(BoundExpr, Test)> {
    let ty = if p.key.ty.oid == oids::BPCHAR { oids::BPCHAR } else { oids::TEXT };
    let text = |s: &str| BoundExpr::constant(Datum::Text(s.into()), TypeId::of(ty));
    let value = text(&p.prefix);
    let mut out = Vec::new();
    if p.exact {
        // A pattern without wildcards pins the key to one value.
        out.extend(prefix_cond(&p.key, "=", &value).map(|mut c| {
            if let ExprKind::Op(o) = &mut c.kind {
                o.op.collation = key.entry_collation;
            }
            (c, Test::Equal(KeyEq::Value(value)))
        }));
        return out;
    }
    let (ge, lt) = if PATTERN_OPCLASSES.contains(&key.opclass) { ("~>=~", "~<~") } else { (">=", "<") };
    out.extend(prefix_cond(&p.key, ge, &value).map(|c| (c, Test::Lower(RangeEnd { value, inclusive: true }))));
    if let Some(end) = prefix_upper_bound(&p.prefix).map(|end| text(&end)) {
        out.extend(prefix_cond(&p.key, lt, &end).map(|c| (c, Test::Upper(RangeEnd { value: end, inclusive: false }))));
    }
    out
}

/// The ranges of `key` that "is contained in this network" quals imply (PG `match_network_function`), by the
/// position of the qual: the addresses from that of the network to its broadcast address with the longest mask.
fn network_tests(env: &CatalogEnv, quals: &[BoundExpr], key: &IndexKey, key_of: &KeyOf<'_>) -> Vec<(usize, Vec<(BoundExpr, Test)>)> {
    let inet = |d: Inet| BoundExpr::constant(Datum::Inet(d), TypeId::of(oids::INET));
    let tests = |(pos, q): (usize, &BoundExpr)| {
        let ExprKind::Op(o) = &q.kind else { return None };
        let [l, r] = o.args.as_slice() else { return None };
        // `<<` and `<<=` with the key on the left, `>>` and `>>=` with it on the right.
        let (side, other, strict) = match o.op.op {
            931 => (l, r, true),
            932 => (l, r, false),
            933 => (r, l, true),
            934 => (r, l, false),
            _ => return None,
        };
        key_of(side)?;
        if env.opclass_info(key.opclass)?.input_type != oids::INET {
            return None;
        }
        let ExprKind::Const(Datum::Inet(net)) = &strip_relabel(other).kind else { return None };
        let (mut first, mut last) = (*net, *net);
        let width = if net.v6 { 16 } else { 4 };
        for (i, (low, high)) in first.addr.iter_mut().zip(last.addr.iter_mut()).take(width).enumerate() {
            let kept = usize::from(net.bits).saturating_sub(i * 8).min(8);
            let host = 0xffu8.checked_shr(kept as u32).unwrap_or(0);
            *low &= !host;
            *high |= host;
        }
        last.bits = if net.v6 { 128 } else { 32 };
        let cond = |name: &str, value: &BoundExpr| {
            let op = builtin_op(name, oids::INET)?;
            let args = vec![side.clone(), value.clone()];
            Some(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args })), TypeId::BOOL))
        };
        let (first, last) = (inet(first), inet(last));
        let lower = cond(if strict { ">" } else { ">=" }, &first)?;
        let upper = cond("<=", &last)?;
        Some((
            pos,
            vec![
                (lower, Test::Lower(RangeEnd { value: first, inclusive: !strict })),
                (upper, Test::Upper(RangeEnd { value: last, inclusive: true })),
            ],
        ))
    };
    quals.iter().enumerate().filter_map(tests).collect()
}

/// Match the classified quals against the key columns of `idx` (PG `match_clauses_to_index`). `None` when none
/// matches.
/// The side of `e` that is the key: `expr`, or without one the column that `id` names.
fn key_side(expr: Option<&BoundExpr>, id: KeyIdentity, e: &BoundExpr, rt: u32) -> Option<(KeyIdentity, TypeId)> {
    match expr {
        Some(expr) => {
            let inner = strip_collate(e);
            (inner == strip_collate(expr)).then_some((id, inner.ty))
        }
        None => scan_column(e, rt).map(|(a, ty)| (KeyIdentity::Column(a), ty)).filter(|(a, _)| *a == id),
    }
}

/// What a row comparison means for the index column where it starts.
struct RowRange {
    pos: usize,
    /// The index condition says all that the qual says.
    exact: bool,
    cond: BoundExpr,
    test: Test,
}

/// The row comparison `q` as a condition on an index, starting at key column `k` (PG `expand_indexqual_rowcompare`).
type KeyCompareFn<'a> = dyn Fn(usize, &BoundExpr) -> Option<(Cmp, QualInfo)> + 'a;
type FoundQualGroup = (usize, bool, Vec<(BoundExpr, Test)>);

/// `compare(j, e)` is how `e` compares key column `j`. Pairs that are no such comparison end the condition, which then
/// also holds for rows that are equal up to there.
fn row_range(
    env: &CatalogEnv,
    keys: &[IndexKey],
    k: usize,
    pos: usize,
    q: &BoundExpr,
    compare: &KeyCompareFn<'_>,
) -> Option<RowRange> {
    let ExprKind::RowCompare(row) = &q.kind else { return None };
    let pair = |i: usize| {
        let args = vec![row.left.get(i)?.clone(), row.right.get(i)?.clone()];
        Some(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: row.ops.get(i)?.clone(), args })), TypeId::BOOL))
    };
    let (cmp, first) = compare(k, &pair(0)?)?;
    if !matches!(cmp, Cmp::Lt | Cmp::Le | Cmp::Gt | Cmp::Ge) {
        return None;
    }
    let mut at = vec![k];
    for i in 1..row.ops.len() {
        let pair = pair(i)?;
        let same = |j: &usize| compare(*j, &pair).is_some_and(|(c, info)| c == cmp && info.commuted == first.commuted);
        let Some(j) = (0..keys.len()).find(same) else { break };
        at.push(j);
    }
    let exact = at.len() == row.ops.len();
    let RowCompare { mut kind, left, right, ops, eq_ops } = (**row).clone();
    let (mut left, mut right) = if first.commuted { (right, left) } else { (left, right) };
    let turned = |ops: Vec<OpRef>| match first.commuted {
        true => ops.iter().map(|o| commuted_op(env, o)).collect::<Option<Vec<_>>>(),
        false => Some(ops),
    };
    let (mut ops, mut eq_ops) = (turned(ops)?, turned(eq_ops)?);
    if first.commuted {
        kind = match kind {
            RowCompareKind::Lt => RowCompareKind::Gt,
            RowCompareKind::Le => RowCompareKind::Ge,
            RowCompareKind::Gt => RowCompareKind::Lt,
            RowCompareKind::Ge => RowCompareKind::Le,
        };
    }
    if !exact {
        [&mut left, &mut right].into_iter().for_each(|side| side.truncate(at.len()));
        eq_ops.truncate(at.len());
        ops = ops.iter().zip(&at).map(|(o, &j)| or_equal(env, o, cmp, &keys[j])).collect::<Option<_>>()?;
        kind = match kind {
            RowCompareKind::Lt | RowCompareKind::Le => RowCompareKind::Le,
            RowCompareKind::Gt | RowCompareKind::Ge => RowCompareKind::Ge,
        };
    }
    let cond = match (at.len(), ops.pop()) {
        (1, Some(op)) => ExprKind::Op(Box::new(OpExpr { op, args: vec![left.pop()?, right.pop()?] })),
        (_, last) => {
            ops.extend(last);
            ExprKind::RowCompare(Box::new(RowCompare { kind, left, right, ops, eq_ops }))
        }
    };
    // A NULL first value is kept: the bound is NULL at run time, so no entry matches (PG keeps the row
    // comparison as an index condition too).
    let end = RangeEnd { value: coerce_value(env, &first.value, first.key_ty)?, inclusive: true };
    let test = if matches!(cmp, Cmp::Lt | Cmp::Le) { Test::Upper(end) } else { Test::Lower(end) };
    Some(RowRange { pos, exact, cond: BoundExpr::new(cond, TypeId::BOOL), test })
}

pub(super) fn build_match(
    env: &CatalogEnv,
    idx: &Index,
    usable: &Usable,
    quals: &[BoundExpr],
    column_infos: &[QualInfo],
    rt: u32,
    allow_other_rels: bool,
) -> Option<IndexMatch> {
    let keys = &idx.key_columns()[..usable.exprs.len()];
    let ids: Vec<KeyIdentity> = keys.iter().enumerate().map(|(i, k)| k.column.map_or(KeyIdentity::Expression(i), KeyIdentity::Column)).collect();
    let column_collation = |key: KeyIdentity| {
        let KeyIdentity::Column(attnum) = key else { return None };
        let rel = env.snapshot().relation(idx.table)?;
        rel.columns.get(usize::try_from(attnum - 1).ok()?).map(|c| c.collation)
    };

    // The conditions by key column, then in the order of the quals. A qual belongs to the first column it matches.
    let mut conds: Vec<BoundExpr> = Vec::new();
    let mut columns: Vec<usize> = Vec::new();
    let mut tests: Vec<Test> = Vec::new();
    let mut matched: Vec<MatchedQual> = Vec::new();
    let mut used = vec![false; quals.len()];
    for (k, (&id, key)) in ids.iter().zip(keys).enumerate() {
        let expr = usable.exprs[k].as_ref();
        let key_of = |e: &BoundExpr| key_side(expr, id, e, rt);
        let infos: Vec<QualInfo> = match expr {
            Some(_) => quals.iter().enumerate().filter_map(|(i, q)| classify(env, q, rt, i, allow_other_rels, &key_of)).collect(),
            None => column_infos.iter().filter(|q| q.key == id).cloned().collect(),
        };
        let mut found: Vec<FoundQualGroup> = Vec::new();
        for q in infos {
            let test = key_cmp(env, &q, key, column_collation(id)).and_then(|cmp| range_test(env, cmp, &q, key));
            if let Some(test) = test {
                found.push((q.pos, q.exact, vec![(q.cond, test)]));
            }
        }
        let compare = |j: usize, e: &BoundExpr| {
            let of = |e: &BoundExpr| key_side(usable.exprs[j].as_ref(), ids[j], e, rt);
            let info = classify(env, e, rt, 0, allow_other_rels, &of)?;
            Some((key_cmp(env, &info, &keys[j], column_collation(ids[j]))?, info))
        };
        for (pos, q) in quals.iter().enumerate() {
            if let Some(row) = row_range(env, keys, k, pos, q, &compare) {
                found.push((row.pos, row.exact, vec![(row.cond, row.test)]));
            }
        }
        for p in prefix_bounds(env, quals, key, &key_of) {
            // The pattern qual itself stays a filter.
            found.push((p.pos, false, prefix_tests(&p, key)));
        }
        for (pos, implied) in network_tests(env, quals, key, &key_of) {
            found.push((pos, false, implied));
        }
        found.sort_by_key(|(pos, ..)| *pos);
        for (pos, exact, implied) in found {
            if implied.is_empty() || std::mem::replace(&mut used[pos], true) {
                continue;
            }
            matched.push(MatchedQual { qual: quals[pos].clone(), exact });
            for (cond, test) in implied {
                conds.push(cond);
                columns.push(k);
                tests.push(test);
            }
        }
    }
    if conds.is_empty() {
        return None;
    }

    // An equality on each column of a prefix, then a range on the next one.
    let mut bounds = IndexBounds::default();
    let mut enforced = vec![false; conds.len()];
    for k in 0..keys.len() {
        let here = || tests.iter().enumerate().filter(|(i, _)| columns[*i] == k);
        // One value is the narrowest.
        let rank = |t: &Test| match t {
            Test::Equal(KeyEq::Value(_)) => Some(0),
            Test::Equal(KeyEq::IsNull) => Some(1),
            Test::Equal(KeyEq::AnyOf(_)) => Some(2),
            _ => None,
        };
        let equal = here().filter_map(|(i, t)| rank(t).map(|r| (r, i, t))).min_by_key(|(r, i, _)| (*r, *i));
        let mut excludes_null = false;
        if let Some((_, i, Test::Equal(eq))) = equal {
            enforced[i] = true;
            excludes_null = *eq != KeyEq::IsNull;
            bounds.eq.push(eq.clone());
        } else {
            for (i, t) in here() {
                match t {
                    Test::Lower(end) if bounds.lower.is_none() => bounds.lower = Some(end.clone()),
                    Test::Upper(end) if bounds.upper.is_none() => bounds.upper = Some(end.clone()),
                    _ => continue,
                }
                // The range ends at the first column of a row; the others are compared with the entries.
                enforced[i] = !matches!(conds[i].kind, ExprKind::RowCompare(_));
                excludes_null = true;
            }
            if !excludes_null && here().any(|(_, t)| matches!(t, Test::NotNull)) {
                bounds.not_null = true;
                excludes_null = true;
            }
        }
        if excludes_null {
            here().filter(|(_, t)| matches!(t, Test::NotNull)).for_each(|(i, _)| enforced[i] = true);
        }
        if equal.is_none() {
            break;
        }
    }

    let eq_cols = bounds.eq.len();
    let unique_point = idx.unique
        && keys.len() == idx.n_key_columns as usize
        && eq_cols == keys.len()
        && bounds.eq.iter().all(|e| matches!(e, KeyEq::Value(_)));
    let covered: Vec<&BoundExpr> = matched.iter().filter(|m| m.exact).map(|m| &m.qual).collect();
    // A row that passes the index conditions passes every condition they imply.
    let remaining = quals
        .iter()
        .filter(|q| !covered.contains(q) && (q.volatility() != Volatility::Immutable || !implied(env, &conds, q)))
        .cloned()
        .collect();
    Some(IndexMatch {
        index_oid: idx.oid,
        bounds,
        tested: (0..conds.len()).filter(|&i| !enforced[i]).collect(),
        conds,
        columns,
        matched,
        remaining,
        unique_point,
        eq_cols,
    })
}

/// The operator a sort in the order of key `k` names: the `<` (`>` when descending) of a user operator
/// class with its own order; `None` for the order of the builtin classes.
fn sort_operator(env: &CatalogEnv, k: &IndexKey, descending: bool) -> Option<OpRef> {
    if index_am::key_rule(env, k.opclass) != Some(KeyRule::Compared) {
        return None;
    }
    let strategy = if descending { 5 } else { 1 };
    op_ref(env, index_am::strategy_operator(env, k.opclass, strategy)?, 0)
}

pub(super) struct IndexOrderSpec<'a> {
    pub keys: &'a [IndexKey],
    pub exprs: &'a [Option<BoundExpr>],
    pub skip: usize,
    pub rt: u32,
    pub table: &'a TableRef,
    pub wanted: &'a [SortKeySpec],
    pub simplified: &'a [BoundExpr],
}

/// The order an index scan in direction `dir` produces: the key columns in index order after the
/// `skip` leading equality-on-constant columns (constant columns are trivially ordered). `exprs` are the keys as
/// [`Usable`] has them. A key expression goes by the name it has in `wanted`, whose expressions `simplified` has in
/// the form of the keys.
pub(super) fn index_ordering(
    env: &CatalogEnv,
    spec: &IndexOrderSpec<'_>,
    dir: ScanDirection,
) -> Vec<SortKeySpec> {
    let IndexOrderSpec { keys, exprs, skip, rt, table, wanted, simplified } = *spec;
    let mut out = Vec::with_capacity(keys.len());
    for (k, expr) in keys.iter().zip(exprs).skip(skip) {
        if PATTERN_OPCLASSES.contains(&k.opclass) {
            // The order of `~<~`, which no sort asks for.
            break;
        }
        let expr = match (k.column, expr) {
            (Some(attnum), _) => {
                let idx0 = usize::try_from(attnum - 1).unwrap_or(0);
                BoundExpr::column(0, rt, attnum, super::col_type(table, idx0)).collated(k.entry_collation)
            }
            (None, Some(expr)) => {
                let entry_coll = k.entry_collation;
                let is_key = |s: &BoundExpr| s.ty == expr.ty && s.collation == entry_coll && strip_collate(s) == strip_collate(expr);
                let Some(w) = wanted.iter().zip(simplified).find(|(_, s)| is_key(s)).map(|(w, _)| w) else { break };
                w.expr.clone()
            }
            (None, None) => break,
        };
        let (descending, nulls_first) = match dir {
            ScanDirection::Forward => (k.descending, k.nulls_first),
            ScanDirection::Backward => (!k.descending, !k.nulls_first),
        };
        let using_op = sort_operator(env, k, descending);
        if using_op.is_none() && index_am::key_rule(env, k.opclass) == Some(KeyRule::Compared) {
            // A class without the operator orders the rows, but no sort can ask for that order.
            break;
        }
        out.push(SortKeySpec { expr, descending, nulls_first, collation: k.collation, using_op });
    }
    out
}

/// PG `fix_indexqual_operand`: strip binary-compatible implicit relabeling from an index key operand
/// so `Index Cond` prints `(b = '12345'::text)` instead of `((b)::text = '12345'::text)`.
pub(super) fn fix_indexqual_operand(mut cond: BoundExpr) -> BoundExpr {
    if let ExprKind::Op(ref mut o) = cond.kind
        && o.args.len() == 2
        && o.op.op < FIRST_NORMAL_OID
    {
        while matches!(&o.args[0].kind, ExprKind::Cast(c) if c.form == CoercionForm::Implicit && matches!(c.plan.steps.as_slice(), [CastStep::Relabel])) {
            let prev = std::mem::replace(&mut o.args[0], BoundExpr::bool_const(false));
            if let ExprKind::Cast(c) = prev.kind {
                o.args[0] = c.arg;
            }
        }
    }
    cond
}
