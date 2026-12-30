//! Qual classification and pattern/collation helpers for btree index matching.
use pgarbor_catalog::index_am::{self, builtin_opclass};
use pgarbor_catalog::model::IndexKey;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{
    ArrayExpr, BoolOp, BoolTestKind, BoundExpr, ExprKind, OpExpr, OpRef, ScalarArrayOp, SubLinkKind,
};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::cast::{find_cast, CastPathway};
use pgarbor_types::catalog_data::{builtin_proc, operators_named, CastContext, Volatility};
use pgarbor_types::array::subscript::construct;
use pgarbor_types::registry::{array_type_of, element_type_of};
use pgarbor_types::text::collate::TextOrder;
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};

use super::index_types::{Cmp, KeyIdentity, KeyOf, QualInfo, C_COLLATIONS, PATTERN_OPCLASSES};
use crate::bitmap::commuted as commuted_op;

/// The comparison `q` makes in the operator class of `key`, `None` when its operator is not in the
/// operator family or compares under another collation (PG `match_opclause_to_indexcol`,
/// `IndexCollMatchesExprColl`).
pub(super) fn key_cmp(env: &CatalogEnv, q: &QualInfo, key: &IndexKey, column_collation: Option<Oid>) -> Option<Cmp> {
    if matches!(q.cmp, Some(Cmp::IsNull | Cmp::NotNull)) {
        return q.cmp;
    }
    if q.icu_collation != key.entry_collation {
        // Strings that are equal under a deterministic collation have the same bytes.
        let by_bytes = key.entry_collation == 0 && matches!(q.cmp, Some(Cmp::Eq | Cmp::AnyEq));
        if !(by_bytes && env.collation_info(q.icu_collation).is_some_and(|c| c.deterministic)) {
            return None;
        }
    } else if q.icu_collation == 0 && key.collation != 0 && q.collation.or(column_collation).is_some_and(|c| c != key.collation) {
        return None;
    }
    if builtin_opclass(key.opclass).is_none() {
        return user_class_cmp(env, q, key.opclass);
    }
    // The text types have operators of their own families: `text = text` is not `bpchar_ops`'s equality
    // (which ignores trailing spaces), so a text-like key only takes the operators of its own class.
    let text_like = |oid: Oid| matches!(oid, oids::TEXT | oids::VARCHAR | oids::BPCHAR);
    let input = builtin_opclass(key.opclass).map(|c| c.input_type)?;
    if q.cmp.is_none() {
        return added_member_cmp(env, q, key.opclass);
    }
    if text_like(input) && text_like(q.operand) && q.operand != input {
        return None;
    }
    let range = matches!(q.cmp?, Cmp::Lt | Cmp::Le | Cmp::Gt | Cmp::Ge);
    q.cmp.filter(|_| !range || q.pattern_op == PATTERN_OPCLASSES.contains(&key.opclass))
}

/// [`key_cmp`] for an operator that a user added to the family of a builtin class, between the class's input type and
/// another. The key encoding serves it only if the comparison the family has for the two types is the class's own: the
/// same internal function, which reads the value as one of the input type. The operator's function has to be that of
/// the class's operator of the same strategy, since the rows the index finds are not tested with it again.
pub(super) fn added_member_cmp(env: &CatalogEnv, q: &QualInfo, opclass: Oid) -> Option<Cmp> {
    let op = if q.commuted { env.operator_info(q.op)?.commutator } else { q.op };
    let input = index_am::opclass_input_type(env, opclass)?;
    let family = index_am::opclass_family(env, opclass)?;
    let member = env
        .family_operators(family)
        .into_iter()
        .find(|m| m.operator == op && m.purpose == b's' && m.lefttype == input && m.righttype != input)?;
    let procs = env.family_procs(family);
    let compare = |right: Oid| procs.iter().find(|p| p.procnum == 1 && p.lefttype == input && p.righttype == right);
    let symbol = |right: Oid| env.internal_symbol(compare(right)?.proc);
    // The value has to be one of the input type already: a cast between the two that calls nothing says so.
    let same_values = matches!(find_cast(env, member.righttype, input, CastContext::Explicit), Ok(Some(CastPathway::Relabel)));
    if !same_values || symbol(member.righttype)? != symbol(input)? {
        return None;
    }
    let own = env
        .family_operators(family)
        .into_iter()
        .find(|m| m.purpose == b's' && m.lefttype == input && m.righttype == input && m.strategy == member.strategy)?;
    let tested = |op: Oid| env.internal_symbol(env.operator_info(op)?.proc).map(str::to_owned);
    if tested(member.operator)? != tested(own.operator)? {
        return None;
    }
    match member.strategy {
        1 => Some(Cmp::Lt),
        2 => Some(Cmp::Le),
        3 => Some(Cmp::Eq),
        4 => Some(Cmp::Ge),
        5 => Some(Cmp::Gt),
        _ => None,
    }
}

/// [`key_cmp`] for a user operator class: the strategy its family gives the operator, over the input
/// type of the class.
fn user_class_cmp(env: &CatalogEnv, q: &QualInfo, opclass: Oid) -> Option<Cmp> {
    let op = if q.commuted { env.operator_info(q.op)?.commutator } else { q.op };
    let input = index_am::opclass_input_type(env, opclass)?;
    let member = env
        .family_operators(index_am::opclass_family(env, opclass)?)
        .into_iter()
        .find(|m| m.operator == op && m.purpose == b's' && m.lefttype == input && m.righttype == input)?;
    let cmp = match member.strategy {
        1 => Cmp::Lt,
        2 => Cmp::Le,
        3 => Cmp::Eq,
        4 => Cmp::Ge,
        5 => Cmp::Gt,
        _ => return None,
    };
    match q.cmp {
        Some(Cmp::AnyEq) => (cmp == Cmp::Eq).then_some(Cmp::AnyEq),
        _ => Some(cmp),
    }
}

/// `e` without the relabels and `COLLATE` clauses around it, which do not change its value.
pub(crate) fn strip_collate(e: &BoundExpr) -> &BoundExpr {
    let e = strip_relabel(e);
    match &e.kind {
        ExprKind::Collate(c) => strip_collate(&c.arg),
        _ => e,
    }
}

fn explicit_collation(e: &BoundExpr) -> Option<Oid> {
    match &strip_relabel(e).kind {
        ExprKind::Collate(c) => Some(c.collation),
        _ => None,
    }
}

/// The fixed prefix every string matching the pattern qual starts with, and whether the pattern
/// matches that string only (PG `like_support.c`).
pub(super) fn pattern_prefix(op: &str, pattern: &str) -> Option<(String, bool)> {
    let mut prefix = String::new();
    let mut chars = pattern.chars();
    let exact = match op {
        "^@" => {
            prefix.push_str(pattern);
            false
        }
        "~~" => loop {
            match chars.next() {
                None => break true,
                Some('%' | '_') => break false,
                Some('\\') => prefix.push(chars.next()?),
                Some(c) => prefix.push(c),
            }
        },
        "~" => return crate::regex_prefix::regex_prefix(pattern),
        // Without regard to case only the characters that have none are fixed.
        "~~*" => loop {
            match chars.next() {
                None => break true,
                Some('%' | '_') => break false,
                Some('\\') => match chars.next()? {
                    c if c.is_alphabetic() => break false,
                    c => prefix.push(c),
                },
                Some(c) if c.is_alphabetic() => break false,
                Some(c) => prefix.push(c),
            }
        },
        _ => return None,
    };
    (exact || !prefix.is_empty()).then_some((prefix, exact))
}

/// The smallest string greater than every string starting with `prefix`, in code point order.
pub(super) fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next = match u32::from(last) + 1 {
            0xD800 => 0xE000,
            n => n,
        };
        if let Some(c) = char::from_u32(next) {
            chars.push(c);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// Index bounds derived from a `LIKE`, `^@` or anchored regex qual on a key.
pub(super) struct PrefixBounds {
    /// Position of the qual.
    pub(super) pos: usize,
    /// The column or expression side of the pattern qual.
    pub(super) key: BoundExpr,
    pub(super) prefix: String,
    pub(super) exact: bool,
}

/// PG `collate_is_c`: the C and POSIX collations, and every collation of the builtin provider (which
/// compares code points), as the database's own may be.
fn collates_as_c(env: &CatalogEnv, collation: Oid) -> bool {
    if C_COLLATIONS.contains(&collation) {
        return true;
    }
    if collation == pgarbor_types::oids::DEFAULT_COLLATION {
        let database = env.snapshot().database(env.database());
        return database.is_some_and(|d| d.locale_provider == b'b' || (d.locale_provider == b'c' && matches!(d.collate.as_str(), "C" | "POSIX")));
    }
    env.collation_info(collation).is_some_and(|c| c.provider == b'b')
}

/// Only a pattern operator class or the C collation orders strings by their prefixes.
pub(super) fn prefix_bounds(env: &CatalogEnv, quals: &[BoundExpr], key: &IndexKey, key_of: &KeyOf<'_>) -> Vec<PrefixBounds> {
    let deterministic = |c: Oid| env.collation_info(c).is_some_and(|c| c.deterministic);
    // Under a nondeterministic key collation only a pattern without wildcards says anything: what it matches
    // is equal to it.
    let merging = key.entry_collation != 0 && !deterministic(key.entry_collation);
    if !merging && !PATTERN_OPCLASSES.contains(&key.opclass) && !collates_as_c(env, key.collation) {
        return Vec::new();
    }
    // A `bpchar` class is another family than text's: it answers only patterns of a `bpchar` operand.
    let bpchar_class = index_am::opclass_input_type(env, key.opclass) == Some(oids::BPCHAR);
    let bounds = |(pos, q): (usize, &BoundExpr)| {
        let implied = implied_prefix_test(q);
        let ExprKind::Op(o) = &implied.as_ref().unwrap_or(q).kind else { return None };
        let [l, r] = o.args.as_slice() else { return None };
        // A nondeterministic collation may match strings with another prefix.
        if o.op.collation != 0 && o.op.collation != key.entry_collation && !deterministic(o.op.collation) {
            return None;
        }
        let (_, key_ty) = key_of(l)?;
        if bpchar_class && l.ty.oid != oids::BPCHAR {
            return None;
        }
        // A `name` key is compared with the text bounds by the operators of the two types.
        if !matches!(key_ty.oid, oids::TEXT | oids::VARCHAR | oids::NAME) {
            return None;
        }
        let ExprKind::Const(Datum::Text(pattern)) = &strip_relabel(strip_collate(strip_relabel(r))).kind else { return None };
        // Only PostgreSQL's own operators mean what their names say.
        if o.op.op >= pgarbor_common::FIRST_NORMAL_OID {
            return None;
        }
        let (mut prefix, mut exact) = pattern_prefix(&o.op.name, pattern)?;
        // The upper bound follows code points, so only the part that every encoding orders alike can use it.
        if matches!(env.text_order(), TextOrder::Bytes(_)) {
            if let Some(end) = prefix.find(|c: char| !c.is_ascii()) {
                prefix.truncate(end);
                exact = false;
            }
            if prefix.is_empty() {
                return None;
            }
        }
        let own = o.op.collation != 0 && !deterministic(o.op.collation);
        if (merging && !exact) || (!merging && own) {
            return None;
        }
        Some(PrefixBounds { pos, key: l.clone(), prefix, exact })
    };
    quals.iter().enumerate().filter_map(bounds).collect()
}

/// `a ^@ b` for a call of `starts_with(a, b)`, which an index may search with while the call stays in the filter
/// (PG `text_starts_with_support`).
pub(crate) fn implied_prefix_test(q: &BoundExpr) -> Option<BoundExpr> {
    let ExprKind::FuncCall(f) = &q.kind else { return None };
    if f.func != F_STARTS_WITH || f.args.len() != 2 {
        return None;
    }
    let mut op = builtin_op("^@", oids::TEXT)?;
    op.collation = f.input_collation;
    Some(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: f.args.clone() })), q.ty))
}

const F_STARTS_WITH: Oid = 3696;

/// A builtin operator over operands of type `ty` that compares bytes.
pub(super) fn builtin_op(name: &str, ty: Oid) -> Option<OpRef> {
    let op = operators_named(name).find(|o| o.left == ty && o.right == ty)?;
    Some(OpRef { op: op.oid, proc: op.proc, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 })
}

/// A reference to operator `oid`.
pub(crate) fn op_ref(env: &CatalogEnv, oid: Oid, collation: Oid) -> Option<OpRef> {
    let op = env.operator_info(oid)?;
    let (volatility, strict) = match builtin_proc(op.proc) {
        Some(p) => (p.volatility, p.strict),
        None => env.snapshot().function(op.proc).map(|f| (f.volatility.to_types(), f.strict))?,
    };
    Some(OpRef { op: op.oid, proc: op.proc, name: op.name, volatility, strict, collation })
}

/// `<=` for a `<` of the operator class of `key`, `>=` for a `>`. The others already hold for equal values.
pub(super) fn or_equal(env: &CatalogEnv, op: &OpRef, cmp: Cmp, key: &IndexKey) -> Option<OpRef> {
    let strategy = match cmp {
        Cmp::Lt => 2,
        Cmp::Gt => 4,
        _ => return Some(op.clone()),
    };
    if op.op >= FIRST_NORMAL_OID {
        return op_ref(env, index_am::strategy_operator(env, key.opclass, strategy)?, op.collation);
    }
    let name = match op.name.as_str() {
        "<" => "<=",
        ">" => ">=",
        "~<~" => "~<=~",
        "~>~" => "~>=~",
        _ => return None,
    };
    let types = operators_named(&op.name).find(|o| o.oid == op.op).map(|o| (o.left, o.right))?;
    op_ref(env, operators_named(name).find(|o| (o.left, o.right) == types)?.oid, op.collation)
}

/// `key OP 'value'`, the derived condition as EXPLAIN shows it in `Index Cond`.
pub(super) fn prefix_cond(key: &BoundExpr, name: &str, value: &BoundExpr) -> Option<BoundExpr> {
    let args = vec![key.clone(), value.clone()];
    let op = if key.ty.oid == oids::NAME {
        let op = operators_named(name).find(|o| o.left == oids::NAME && o.right == oids::TEXT)?;
        OpRef { op: op.oid, proc: op.proc, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 }
    } else {
        builtin_op(name, if key.ty.oid == oids::BPCHAR { oids::BPCHAR } else { oids::TEXT })?
    };
    Some(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args })), TypeId::BOOL))
}

/// Interesting type families for cross-type comparisons (same family, implicit cast of the value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Family {
    Int,
    Float,
    Text,
    DateTime,
    Numeric,
}

pub(super) fn family(oid: Oid) -> Option<Family> {
    match oid {
        oids::INT2 | oids::INT4 | oids::INT8 => Some(Family::Int),
        oids::FLOAT4 | oids::FLOAT8 => Some(Family::Float),
        oids::TEXT | oids::VARCHAR | oids::BPCHAR => Some(Family::Text),
        oids::DATE | oids::TIMESTAMP | oids::TIMESTAMPTZ => Some(Family::DateTime),
        oids::NUMERIC => Some(Family::Numeric),
        _ => None,
    }
}

/// `(attnum, type)` when `e` is a plain attribute of this scan (level 0, range-table index `rt`).
pub(super) fn scan_column(e: &BoundExpr, rt: u32) -> Option<(i16, TypeId)> {
    let inner = strip_collate(e);
    match &inner.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum > 0 => Some((c.attnum, inner.ty)),
        _ => None,
    }
}

/// A value usable by an index bound: no same-level columns (other than the scanned relation when
/// `allow_other_rels` is false: nothing at level 0 at all), no volatile functions, no correlated
/// sub-plans and no aggregate-like nodes. Stable and immutable expressions, parameters, outer
/// references and the results of init-plans (run once per execution) pass.
pub(crate) fn value_ok(e: &BoundExpr, rt: u32, allow_other_rels: bool) -> bool {
    // An init-plan's output, an uncorrelated subplan whose test references no disallowed local
    // column, or a subplan correlated only to outer/parameterized relations (`levels_up > 0`,
    // `MARK_LEVEL`, or another rel when `allow_other_rels`) is invariant across all rows of `rt`
    // (PG `indxpath.c:match_clause_to_indexcol`).
    let ok_subplan = |sp: &pgarbor_sql::ir::SubPlanRef| {
        let test_ok = sp.test.as_deref().is_none_or(|t| value_ok(t, rt, allow_other_rels));
        if !test_ok {
            return false;
        }
        if sp.args.is_empty() {
            return matches!(sp.kind, SubLinkKind::Scalar | SubLinkKind::Array)
                || sp.test.as_deref().is_none_or(|t| {
                    !t.any(&mut |x| {
                        matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && (!allow_other_rels || c.rt_index == rt))
                    })
                });
        }
        // Require every arg to be valid for this scan AND at least one arg to reference an outer
        // rel or runtime parameter (so a constant-arg placeholder subplan stays rejected).
        sp.args.iter().all(|a| value_ok(a, rt, allow_other_rels))
            && sp.args.iter().any(|a| {
                a.any(&mut |x| match &x.kind {
                    ExprKind::Column(c) => c.levels_up > 0 || (allow_other_rels && c.rt_index != rt),
                    ExprKind::Param(_) => true,
                    _ => false,
                })
            })
    };
    let params = e.clone().transform(&mut |n: BoundExpr| -> Result<BoundExpr> {
        Ok(match &n.kind {
            ExprKind::SubPlan(sp) if ok_subplan(sp) => BoundExpr::null(n.ty),
            _ => n,
        })
    });
    let Ok(e) = params else { return false };
    if e.volatility() == Volatility::Volatile {
        return false;
    }
    !e.any(&mut |n| match &n.kind {
        ExprKind::Column(c) => c.levels_up == 0 && (!allow_other_rels || c.rt_index == rt),
        ExprKind::Aggref(_)
        | ExprKind::WindowFunc(_)
        | ExprKind::Grouping(_)
        | ExprKind::CaseTestValue
        | ExprKind::InputRef(_)
        | ExprKind::OuterRef(_)
        | ExprKind::SubLink(_)
        | ExprKind::SubPlan(_)
        | ExprKind::SetToDefault { .. } => true,
        _ => false,
    })
}

/// `key = true` or `key = false` for a conjunct that is a boolean key, possibly under `NOT` or `IS [NOT] TRUE` and the
/// like (PG `match_boolean_index_clause`), and whether that is all it says.
fn truth_test<'e>(e: &'e BoundExpr, key_of: &KeyOf<'_>) -> Option<(&'e BoundExpr, bool, bool)> {
    let is_key = |e: &BoundExpr| e.ty.oid == oids::BOOL && key_of(e).is_some();
    if is_key(e) {
        return Some((e, true, true));
    }
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::Not => {
            let [arg] = b.args.as_slice() else { return None };
            is_key(arg).then_some((arg, false, true))
        }
        ExprKind::BooleanTest(t) if is_key(&t.arg) => match t.test {
            BoolTestKind::IsTrue => Some((&t.arg, true, true)),
            BoolTestKind::IsFalse => Some((&t.arg, false, true)),
            _ => None,
        },
        _ => None,
    }
}

/// `key = ANY (array)` for arms that all are `key = value`, with one operator and one type of value (PG
/// `match_orclause_to_indexcol`).
fn any_of_arms(env: &CatalogEnv, arms: &[BoundExpr], rt: u32, key_of: &KeyOf<'_>) -> Option<BoundExpr> {
    let mut same: Option<(OpRef, BoundExpr)> = None;
    let mut elements = Vec::with_capacity(arms.len());
    let mut equalities = true;
    for arm in arms {
        let ExprKind::Op(_) = &arm.kind else { return None };
        let q = classify(env, arm, rt, 0, false, key_of).filter(|q| q.cmp.is_some() && q.collation.is_none())?;
        equalities &= q.cmp == Some(Cmp::Eq);
        let ExprKind::Op(o) = q.cond.kind else { return None };
        let [key, value] = <[BoundExpr; 2]>::try_from(o.args).ok()?;
        match &same {
            Some((op, first)) if *op != o.op || strip_collate(first) != strip_collate(&key) => return None,
            Some(_) => {}
            None => same = Some((o.op, key)),
        }
        elements.push(value);
    }
    let (op, left) = same?;
    let elem_type = elements.first()?.ty.oid;
    if elements.iter().any(|v| v.ty.oid != elem_type) {
        return None;
    }
    let ty = TypeId::of(array_type_of(env, elem_type)?);
    let constants: Option<Vec<Datum>> = elements.iter().map(|v| v.as_const().cloned()).collect();
    // Only an end of the values bounds a range, and it has to be known to be found.
    if !equalities && !(super::index_match::is_integer(elem_type) && constants.is_some()) {
        return None;
    }
    let right = match constants {
        Some(items) if !items.iter().any(|d| matches!(d, Datum::Array(_))) => {
            BoundExpr::constant(Datum::Array(Box::new(construct(elem_type, items, false).ok()?)), ty)
        }
        _ => BoundExpr::new(ExprKind::Array(Box::new(ArrayExpr { elements, elem_type, multidims: false })), ty),
    };
    Some(BoundExpr::new(ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp { op, use_or: true, left, right })), TypeId::BOOL))
}

/// Classify one conjunct as `key OP value`, `key = ANY(array)` or a test of `key` alone on this scan.
pub(super) fn classify(
    env: &CatalogEnv,
    e: &BoundExpr,
    rt: u32,
    pos: usize,
    allow_other_rels: bool,
    key_of: &KeyOf<'_>,
) -> Option<QualInfo> {
    if let Some((arg, truth, exact)) = truth_test(e, key_of) {
        let (key, key_ty) = key_of(arg)?;
        let value = BoundExpr::bool_const(truth);
        let op = builtin_op("=", oids::BOOL)?;
        let (cmp, id) = (Some(Cmp::Eq), op.op);
        let cond = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![arg.clone(), value.clone()] })), TypeId::BOOL);
        return Some(QualInfo { pos, key, key_ty, operand: key_ty.oid, cmp, op: id, commuted: false, value, pattern_op: false, collation: None, icu_collation: 0, cond, exact });
    }
    match &e.kind {
        ExprKind::Op(o) if o.args.len() == 2 => {
            let (l, r) = (&o.args[0], &o.args[1]);
            let (commuted, found, key_side, value) = match key_of(l) {
                Some(found) => (false, found, l, r),
                None => (true, key_of(r)?, r, l),
            };
            if !value_ok(value, rt, allow_other_rels) {
                return None;
            }
            let (key, key_ty) = found;
            let cmp = Cmp::from_op(&o.op.name).filter(|_| o.op.op < FIRST_NORMAL_OID);
            let pattern_op = o.op.name.starts_with('~');
            let cond = if commuted {
                let args = vec![key_side.clone(), value.clone()];
                BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: commuted_op(env, &o.op)?, args })), e.ty)
            } else {
                e.clone()
            };
            Some(QualInfo {
                pos,
                key,
                key_ty,
                operand: key_side.ty.oid,
                cmp: if commuted { cmp.map(Cmp::commute) } else { cmp },
                op: o.op.op,
                commuted,
                value: value.clone(),
                pattern_op,
                collation: explicit_collation(key_side).or(explicit_collation(value)),
                icu_collation: if pattern_op { 0 } else { o.op.collation },
                cond,
                exact: true,
            })
        }
        ExprKind::ScalarArrayOp(s) if s.use_or && s.op.name == "=" && s.op.op < pgarbor_common::FIRST_NORMAL_OID => {
            let (key, key_ty) = key_of(&s.left)?;
            // Any array-valued expression (literal, parameter, outer reference), expanded at run time.
            let elem_type = match &s.right.kind {
                ExprKind::Array(arr) => arr.elem_type,
                _ => element_type_of(env, s.right.ty.oid)?,
            };
            let text_like = |oid| matches!(oid, oids::TEXT | oids::VARCHAR);
            // Integers of another width are searched for as values of the key type, if they are known now.
            let resized = super::index_match::is_integer(elem_type) && super::index_match::is_integer(key_ty.oid) && matches!(s.right.kind, ExprKind::Const(_));
            // `name_ops` includes `name = text` (opfamily 1994); accept constant text arrays whose elements
            // can be filtered to <= 63 bytes in `resized_array` so executor casts never truncate into false matches.
            let name_text = key_ty.oid == oids::NAME && text_like(elem_type) && matches!(s.right.kind, ExprKind::Const(_));
            let comparable = elem_type == key_ty.oid || resized || name_text || (text_like(elem_type) && text_like(key_ty.oid));
            if !comparable || !value_ok(&s.right, rt, allow_other_rels) {
                return None;
            }
            let collation = explicit_collation(&s.right);
            let value = s.right.clone();
            let (cmp, op) = (Some(Cmp::AnyEq), s.op.op);
            let icu_collation = s.op.collation;
            Some(QualInfo { pos, key, key_ty, operand: s.left.ty.oid, cmp, op, commuted: false, value, pattern_op: false, collation, icu_collation, cond: e.clone(), exact: true })
        }
        // `key < ANY (array)` is the comparison with the greatest element, `>` with the least.
        ExprKind::ScalarArrayOp(s) if s.use_or && s.op.op < pgarbor_common::FIRST_NORMAL_OID => {
            let (key, key_ty) = key_of(&s.left)?;
            let cmp = match s.op.name.as_str() {
                "<" => Cmp::Lt,
                "<=" => Cmp::Le,
                ">" => Cmp::Gt,
                ">=" => Cmp::Ge,
                _ => return None,
            };
            let ExprKind::Const(Datum::Array(a)) = &s.right.kind else { return None };
            let elem_type = element_type_of(env, s.right.ty.oid)?;
            if !super::index_match::is_integer(elem_type) || !super::index_match::is_integer(key_ty.oid) {
                return None;
            }
            let numbers = a.items.iter().filter_map(|d| match d {
                Datum::Int2(v) => Some((i64::from(*v), d)),
                Datum::Int4(v) => Some((i64::from(*v), d)),
                Datum::Int8(v) => Some((*v, d)),
                _ => None,
            });
            let end = match cmp {
                Cmp::Lt | Cmp::Le => numbers.max_by_key(|(v, _)| *v),
                _ => numbers.min_by_key(|(v, _)| *v),
            };
            let value = BoundExpr::constant(end?.1.clone(), TypeId::of(elem_type));
            let (cmp, op) = (Some(cmp), s.op.op);
            Some(QualInfo { pos, key, key_ty, operand: key_ty.oid, cmp, op, commuted: false, value, pattern_op: false, collation: None, icu_collation: 0, cond: e.clone(), exact: true })
        }
        ExprKind::Bool(b) if b.op == BoolOp::Or => {
            let any = any_of_arms(env, &b.args, rt, key_of)?;
            classify(env, &any, rt, pos, allow_other_rels, key_of)
        }
        ExprKind::NullTest(t) if !t.row_semantics => {
            let (key, key_ty) = key_of(&t.arg)?;
            let value = BoundExpr::constant(Datum::Null, key_ty);
            let cmp = Some(if t.is_null { Cmp::IsNull } else { Cmp::NotNull });
            Some(QualInfo { pos, key, key_ty, operand: key_ty.oid, cmp, op: 0, commuted: false, value, pattern_op: false, collation: None, icu_collation: 0, cond: e.clone(), exact: true })
        }
        _ => None,
    }
}

/// The column, operator and type of value of a conjunct `column = value`, whichever way round it is written.
pub(crate) fn comparison(env: &CatalogEnv, e: &BoundExpr, rt: u32) -> Option<(i16, OpRef, Oid)> {
    let ExprKind::Op(_) = &e.kind else { return None };
    let column = |e: &BoundExpr| scan_column(e, rt).map(|(attnum, ty)| (KeyIdentity::Column(attnum), ty));
    let q = classify(env, e, rt, 0, false, &column).filter(|q| q.cmp.is_some() && q.collation.is_none())?;
    match (q.key, q.cond.kind) {
        (KeyIdentity::Column(attnum), ExprKind::Op(o)) => Some((attnum, o.op, q.value.ty.oid)),
        _ => None,
    }
}

/// Whether an index on a column can look for all `arms` of an OR at once, as `column = ANY (array)`.
pub(crate) fn is_array_condition(env: &CatalogEnv, arms: &[BoundExpr], rt: u32) -> bool {
    let column = |e: &BoundExpr| scan_column(e, rt).map(|(attnum, ty)| (KeyIdentity::Column(attnum), ty));
    any_of_arms(env, arms, rt, &column).is_some_and(|any| classify(env, &any, rt, 0, false, &column).is_some())
}

/// All classifiable conjuncts of `quals`, keeping their positions.
pub(super) fn collect_infos(env: &CatalogEnv, quals: &[BoundExpr], rt: u32, allow_other_rels: bool) -> Vec<QualInfo> {
    let column = |e: &BoundExpr| scan_column(e, rt).map(|(attnum, ty)| (KeyIdentity::Column(attnum), ty));
    quals.iter().enumerate().filter_map(|(i, q)| classify(env, q, rt, i, allow_other_rels, &column)).collect()
}
