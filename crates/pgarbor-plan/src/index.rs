//! Access path selection for base tables: seq scan vs btree index scan (PLN-05). PG references:
//! `optimizer/path/indxpath.c` (`create_index_paths`, `match_clause_to_index`,
//! `match_clause_to_indexcol`, `build_index_paths`, `index_pathkeys_are_useful`),
//! `optimizer/path/pathkeys.c` (`build_index_pathkeys`), `plancat.c` (`get_relation_info`),
//! `access/nbtree/nbtutils.c` (`_bt_preprocess_keys` for range/equality combination rules).
//!
//! ## `choose_scan(st, scan, wanted_order)`
//! Input: a [`LogicalScan`] over `ScanSource::Table` (virtual relations: `VirtualScan` with
//! `eq_filters` for `col = const` conjuncts, no indexes), its `quals`, and optionally the sort order the
//! parent would like (`wanted_order`: ORDER BY keys when this scan is the only/driving relation).
//! Output: a `PlanNode` of kind `SeqScan` or `IndexScan` (bind-time exprs; `needed` = all true until
//! setrefs narrows it).
//!
//! ### Qual matching (a conjunct matches key column `k` of btree index `I` when)
//! * shape `key OP value` or `value OP key` (commute with the operator's commutator for the second form),
//!   `OP` one of `=`, `<`, `<=`, `>`, `>=` (by operator name AND being a btree comparison operator of
//!   the key's type family), also `key = ANY(array)` / `key IN (...)` (ScalarArrayOp `use_or`, any array-valued expression, so parameters too), `key IS
//!   NULL` (`IS NOT NULL` is not used);
//! * range operators must be those of the key's operator class (`~<~` and friends for
//!   `*_pattern_ops`), and the comparison collation must be the index collation;
//! * `LIKE`, `^@` and anchored regex prefixes give bounds under a pattern class or the C collation,
//!   with the pattern kept as a filter;
//! * `key` is exactly `Column{levels_up: 0, rt_index == scan.rt_index, attnum == I.keys[k].column}`
//!   (relabel-only implicit casts allowed), or for an expression key the stored expression bound and
//!   simplified like the quals;
//! * `value` contains no columns of the same level and no volatile functions (constants, params, outer
//!   references, stable functions allowed; evaluated once at scan start);
//! * operand types: same type, or same builtin btree opfamily pair (int2/int4/int8; float4/float8; text/
//!   varchar/bpchar-with-text; date/timestamp/timestamptz; numeric only with numeric); otherwise skip.
//!   When the value type differs, wrap the value in a `Cast` to the key type (planner-created implicit
//!   cast plan via `cast::plan_cast`) so the executor can encode it.
//! * Prefix rule: usable equality quals must cover a LEADING prefix `k = 0..m-1`; after the equality
//!   prefix at most one range column (`lower` and/or `upper` from `>`/`>=`/`<`/`<=` conjuncts - keep the
//!   tightest constant pair only if both are literals, else keep the first of each side and leave the
//!   others as filter). Anything not consumed stays in `IndexScan::filter`.
//! * Partial indexes (`Index::predicate`): usable when the quals imply the predicate (`crate::predicate`).
//! * Only `valid` btree indexes.
//!
//! ### Choice
//! 1. [`candidates`]: every index with a matching qual, one whose predicate the quals imply, one that holds
//!    every column the scan needs ([`index_only`]), and for a cursor one that gives the wanted order.
//! 2. [`cheapest`] compares their costs (`crate::scan_cost`), as a plain, index-only or bitmap scan, with each
//!    other and with a sequential scan. A way that is switched off is used for want of another.
//! 3. A cursor takes the wanted order from the best index that has it. The inner side of a nested loop, whose
//!    cost per loop nobody computes, takes the index with the best [`Score`].
//! 4. An index of another method that answers a qual (`crate::bitmap`) is used if no btree bounds the scan.
//!
//! ## Output node details
//! `IndexScan.index_cond` lists the consumed conjuncts (EXPLAIN `Index Cond`), `filter` the rest;
//! `recheck_index_cond = false` for exact bounds. `ordering` of the node is set from the index keys
//! (for the equality-prefix columns the remaining order columns) so `sort_limit` can skip a Sort.
use pgarbor_catalog::index_am::{self, builtin_opclass, KeyRule};
use pgarbor_catalog::model::{IndexKey, IndexMethod};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::predicate::{implied_by, strip_relabel};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ColumnRef, ExprKind, OpExpr, OpRef, SubLinkKind};
use pgarbor_types::cast::{plan_cast, CastPlan};
use pgarbor_types::catalog_data::{builtin_proc, operators_named, CastContext, Volatility};
use pgarbor_types::registry::element_type_of;
use pgarbor_types::text::collate::TextOrder;
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};

use crate::bitmap::key_expr;
use crate::context::{PlanOptions, PlannerState};
use crate::cost;
use crate::logical::{LogicalScan, ScanSource};
use crate::plan::{
    BitmapHeapScan, BitmapIndexScan, Estimate, IndexBounds, IndexKeyRef, IndexOnly, IndexRef, IndexScan, KeyEq, NodeKind, OutCol, PlanNode, RangeEnd,
    ScanDirection, SeqScan, SortKeySpec, TableRef, VirtualScan,
};
use crate::relstats::RelEstimate;
use crate::scan_cost::{self, Cost, IndexSearch};
use crate::simplify::{make_and, split_conjuncts};

/// Cost constants (PG `costsize.c` defaults, see the `cost` module docs).
const CPU_TUPLE_COST: f64 = 0.01;
const CPU_INDEX_TUPLE_COST: f64 = 0.005;
const SEQ_PAGE_COST: f64 = 1.0;
const RANDOM_PAGE_COST: f64 = 4.0;
/// PG `DEFAULT_EQ_SEL`.
const DEFAULT_EQ_SEL: f64 = 0.005;

/// Comparison of a qual against one key column, normalized to `key OP value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cmp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
    /// `key = ANY (array)`.
    AnyEq,
    /// `key IS NULL`.
    IsNull,
}

impl Cmp {
    fn from_op(name: &str) -> Option<Cmp> {
        match name {
            "=" => Some(Cmp::Eq),
            "<" | "~<~" => Some(Cmp::Lt),
            "<=" | "~<=~" => Some(Cmp::Le),
            ">" | "~>~" => Some(Cmp::Gt),
            ">=" | "~>=~" => Some(Cmp::Ge),
            _ => None,
        }
    }

    /// The operator with its operands swapped (`value < key` is `key > value`).
    fn commute(self) -> Cmp {
        match self {
            Cmp::Lt => Cmp::Gt,
            Cmp::Le => Cmp::Ge,
            Cmp::Gt => Cmp::Lt,
            Cmp::Ge => Cmp::Le,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyIdentity {
    Column(i16),
    Expression(usize),
}

/// One conjunct that can be used as an index condition on a key of the scanned relation.
#[derive(Clone, Debug)]
struct QualInfo {
    /// Position of the conjunct in the quals it was taken from.
    pos: usize,
    key: KeyIdentity,
    /// Type of the key column.
    key_ty: TypeId,
    /// What the builtin operator classes take the operator for; `None` for any other operator, which
    /// only a user operator class can know ([`key_cmp`]).
    cmp: Option<Cmp>,
    /// The operator as written, and whether the key is its right operand.
    op: Oid,
    commuted: bool,
    /// The value side (for `AnyEq`: the array expression), not yet coerced to the key type.
    value: BoundExpr,
    /// The operator is one of the `*_pattern_ops` comparisons (`~<~` and friends).
    pattern_op: bool,
    /// An explicit `COLLATE` on the value side, which decides the comparison's collation.
    collation: Option<Oid>,
    /// `OpRef::collation` of the operator, 0 where it compares bytes.
    icu_collation: Oid,
}

/// `text_pattern_ops`, `varchar_pattern_ops`, `bpchar_pattern_ops` of btree.
const PATTERN_OPCLASSES: [Oid; 3] = [4217, 4218, 4219];
/// The `C` and `POSIX` collations.
const C_COLLATIONS: [Oid; 2] = [950, 951];

/// The comparison `q` makes in the operator class of `key`, `None` when its operator is not in the
/// operator family or compares under another collation (PG `match_opclause_to_indexcol`,
/// `IndexCollMatchesExprColl`).
fn key_cmp(env: &CatalogEnv, q: &QualInfo, key: &IndexKey, column_collation: Option<Oid>) -> Option<Cmp> {
    if q.cmp == Some(Cmp::IsNull) {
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
    let range = matches!(q.cmp?, Cmp::Lt | Cmp::Le | Cmp::Gt | Cmp::Ge);
    q.cmp.filter(|_| !range || q.pattern_op == PATTERN_OPCLASSES.contains(&key.opclass))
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
fn pattern_prefix(op: &str, pattern: &str) -> Option<(String, bool)> {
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
        "~" => {
            if chars.next() != Some('^') || pattern.contains('|') {
                return None;
            }
            loop {
                match chars.next() {
                    None => break false,
                    Some('$') => break chars.next().is_none(),
                    // The preceding character may be repeated zero times.
                    Some('*' | '?' | '{') => {
                        prefix.pop();
                        break false;
                    }
                    Some('.' | '+' | '(' | ')' | '[' | ']' | '\\' | '^') => break false,
                    Some(c) => prefix.push(c),
                }
            }
        }
        _ => return None,
    };
    (exact || !prefix.is_empty()).then_some((prefix, exact))
}

/// The smallest string greater than every string starting with `prefix`, in code point order.
fn prefix_upper_bound(prefix: &str) -> Option<String> {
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
struct PrefixBounds {
    /// The column or expression side of the pattern qual.
    key: BoundExpr,
    prefix: String,
    exact: bool,
}

/// Only a pattern operator class or the C collation orders strings by their prefixes.
fn prefix_bounds(env: &CatalogEnv, quals: &[BoundExpr], key: &IndexKey, key_of: &KeyOf<'_>) -> Option<PrefixBounds> {
    if !PATTERN_OPCLASSES.contains(&key.opclass) && !C_COLLATIONS.contains(&key.collation) {
        return None;
    }
    quals.iter().find_map(|q| {
        let ExprKind::Op(o) = &q.kind else { return None };
        let [l, r] = o.args.as_slice() else { return None };
        // A nondeterministic collation may match strings with another prefix.
        if o.op.collation != 0 && !env.collation_info(o.op.collation).is_some_and(|c| c.deterministic) {
            return None;
        }
        let (_, key_ty) = key_of(l)?;
        if !matches!(key_ty.oid, oids::TEXT | oids::VARCHAR) {
            return None;
        }
        let ExprKind::Const(Datum::Text(pattern)) = &strip_relabel(r).kind else { return None };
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
        Some(PrefixBounds { key: l.clone(), prefix, exact })
    })
}

/// `key OP 'value'`, the derived condition as EXPLAIN shows it in `Index Cond`.
fn prefix_cond(key: &BoundExpr, name: &str, value: &str, bool_ty: TypeId) -> Option<BoundExpr> {
    let op = operators_named(name).find(|o| o.left == oids::TEXT && o.right == oids::TEXT)?;
    let value = BoundExpr::constant(Datum::Text(value.into()), TypeId::of(oids::TEXT));
    let op = OpRef { op: op.oid, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    Some(BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op, args: vec![key.clone(), value] })), ty: bool_ty, collation: 0 })
}

/// Interesting type families for cross-type comparisons (same family, implicit cast of the value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Int,
    Float,
    Text,
    DateTime,
    Numeric,
}

fn family(oid: Oid) -> Option<Family> {
    match oid {
        oids::INT2 | oids::INT4 | oids::INT8 => Some(Family::Int),
        oids::FLOAT4 | oids::FLOAT8 => Some(Family::Float),
        oids::TEXT | oids::VARCHAR | oids::BPCHAR => Some(Family::Text),
        oids::DATE | oids::TIMESTAMP | oids::TIMESTAMPTZ => Some(Family::DateTime),
        oids::NUMERIC => Some(Family::Numeric),
        _ => None,
    }
}

/// Recognizes a key of the index being matched by column or expression position.
type KeyOf<'a> = dyn Fn(&BoundExpr) -> Option<(KeyIdentity, TypeId)> + 'a;

/// `(attnum, type)` when `e` is a plain attribute of this scan (level 0, range-table index `rt`).
fn scan_column(e: &BoundExpr, rt: u32) -> Option<(i16, TypeId)> {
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
    // An init-plan's output is a parameter to the scan, whatever its sub-query calls.
    let params = e.clone().transform(&mut |n: BoundExpr| -> Result<BoundExpr> {
        Ok(match &n.kind {
            ExprKind::SubPlan(sp)
                if matches!(sp.kind, SubLinkKind::Scalar | SubLinkKind::Array) && sp.args.is_empty() =>
            {
                BoundExpr::null(n.ty)
            }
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

/// Classify one conjunct as `key OP value` (or `key = ANY(array)`) on this scan.
fn classify(
    env: &CatalogEnv,
    e: &BoundExpr,
    rt: u32,
    pos: usize,
    allow_other_rels: bool,
    key_of: &KeyOf<'_>,
) -> Option<QualInfo> {
    match &e.kind {
        ExprKind::Op(o) if o.args.len() == 2 => {
            let op = o.op.op;
            let cmp = Cmp::from_op(&o.op.name).filter(|_| op < FIRST_NORMAL_OID);
            let l = &o.args[0];
            let r = &o.args[1];
            if let Some((key, key_ty)) = key_of(l) {
                if !value_ok(r, rt, allow_other_rels) {
                    return None;
                }
                let pattern_op = o.op.name.starts_with('~');
                let icu_collation = if pattern_op { 0 } else { o.op.collation };
                let collation = explicit_collation(l).or(explicit_collation(r));
                return Some(QualInfo { pos, key, key_ty, cmp, op, commuted: false, value: r.clone(), pattern_op, collation, icu_collation });
            }
            if let Some((key, key_ty)) = key_of(r) {
                if !value_ok(l, rt, allow_other_rels) {
                    return None;
                }
                let pattern_op = o.op.name.starts_with('~');
                let icu_collation = if pattern_op { 0 } else { o.op.collation };
                let collation = explicit_collation(r).or(explicit_collation(l));
                let cmp = cmp.map(Cmp::commute);
                return Some(QualInfo { pos, key, key_ty, cmp, op, commuted: true, value: l.clone(), pattern_op, collation, icu_collation });
            }
            None
        }
        ExprKind::ScalarArrayOp(s) if s.use_or && s.op.name == "=" => {
            let (key, key_ty) = key_of(&s.left)?;
            // Any array-valued expression (literal, parameter, outer reference), expanded at run time.
            let elem_type = match &s.right.kind {
                ExprKind::Array(arr) => arr.elem_type,
                _ => element_type_of(env, s.right.ty.oid)?,
            };
            let text_like = |oid| matches!(oid, oids::TEXT | oids::VARCHAR);
            let comparable = elem_type == key_ty.oid || (text_like(elem_type) && text_like(key_ty.oid));
            if !comparable || !value_ok(&s.right, rt, allow_other_rels) {
                return None;
            }
            let collation = explicit_collation(&s.right);
            let value = s.right.clone();
            let (cmp, op) = (Some(Cmp::AnyEq), s.op.op);
            let icu_collation = s.op.collation;
            Some(QualInfo { pos, key, key_ty, cmp, op, commuted: false, value, pattern_op: false, collation, icu_collation })
        }
        ExprKind::NullTest(t) if t.is_null && !t.row_semantics => {
            let (key, key_ty) = key_of(&t.arg)?;
            let value = BoundExpr::constant(Datum::Null, key_ty);
            let cmp = Some(Cmp::IsNull);
            Some(QualInfo { pos, key, key_ty, cmp, op: 0, commuted: false, value, pattern_op: false, collation: None, icu_collation: 0 })
        }
        _ => None,
    }
}

/// All classifiable conjuncts of `quals`, keeping their positions.
fn collect_infos(env: &CatalogEnv, quals: &[BoundExpr], rt: u32, allow_other_rels: bool) -> Vec<QualInfo> {
    let column = |e: &BoundExpr| scan_column(e, rt).map(|(attnum, ty)| (KeyIdentity::Column(attnum), ty));
    quals.iter().enumerate().filter_map(|(i, q)| classify(env, q, rt, i, allow_other_rels, &column)).collect()
}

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
    if fam == Family::Int {
        if let Some(v) = int_const(value) {
            if fits(v, key_ty.oid) {
                if let Ok(plan) = plan_cast(env, from, target, CastContext::Assignment) {
                    return Some(cast_node(value, plan));
                }
            }
        }
    }
    None
}

/// Bound value of a range condition (a NULL bound never yields a range).
fn range_value(env: &CatalogEnv, q: &QualInfo) -> Option<BoundExpr> {
    if q.value.is_null_const() {
        return None;
    }
    coerce_value(env, &q.value, q.key_ty)
}

/// Key columns of `idx` usable for matching: the key columns before the first expression key.
fn plain_key_columns(idx: &Index) -> &[IndexKey] {
    let keys = idx.key_columns();
    let n = keys.iter().take_while(|k| k.column.is_some()).count();
    &keys[..n]
}

/// What a btree index offers one particular scan.
struct Usable {
    /// The leading key columns that can be matched: the bound expression for an expression key,
    /// `None` for a plain column.
    exprs: Vec<Option<BoundExpr>>,
    /// Conjuncts of the partial index predicate (empty for a full index).
    predicate: Vec<BoundExpr>,
}

/// Whether `idx` can serve a scan of `table_oid` filtered by `quals`: a valid btree whose partial
/// predicate, if any, the quals imply.
fn index_usable(
    st: &mut PlannerState,
    idx: &Index,
    table_oid: Oid,
    rt: u32,
    quals: &[BoundExpr],
) -> Result<Option<Usable>> {
    if idx.table != table_oid || !idx.valid || idx.method != IndexMethod::Btree {
        return Ok(None);
    }
    let mut predicate = Vec::new();
    if let Some(stored) = &idx.predicate {
        let Some(bound) = key_expr(st, stored, table_oid, rt)? else { return Ok(None) };
        predicate = split_conjuncts(bound);
        if !predicate.iter().all(|p| implied_by(quals, p)) {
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

/// Match the classified quals against the key columns of `idx`: equality prefix, then one range
/// on the next key column. `None` when neither an equality nor a range is consumed.
fn build_match(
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
    let mut infos = column_infos.to_vec();
    for (expr, id) in usable.exprs.iter().zip(&ids) {
        let Some(expr) = expr else { continue };
        let key_of = |e: &BoundExpr| {
            let inner = strip_collate(e);
            (inner == strip_collate(expr)).then_some((*id, inner.ty))
        };
        infos.extend(quals.iter().enumerate().filter_map(|(i, q)| classify(env, q, rt, i, allow_other_rels, &key_of)));
    }
    let column_collation = |key: KeyIdentity| {
        let KeyIdentity::Column(attnum) = key else { return None };
        let rel = env.snapshot().relation(idx.table)?;
        rel.columns.get(usize::try_from(attnum - 1).ok()?).map(|c| c.collation)
    };
    let infos: Vec<(Cmp, QualInfo)> = infos
        .into_iter()
        .filter_map(|q| {
            let k = ids.iter().position(|id| *id == q.key)?;
            key_cmp(env, &q, &keys[k], column_collation(q.key)).map(|cmp| (cmp, q))
        })
        .collect();
    let prefix_of = |k: usize| {
        let identity = ids[k];
        match &usable.exprs[k] {
            Some(expr) => prefix_bounds(env, quals, &keys[k], &|e: &BoundExpr| {
                let inner = strip_collate(e);
                (inner == strip_collate(expr)).then_some((identity, inner.ty))
            }),
            None => prefix_bounds(env, quals, &keys[k], &|e: &BoundExpr| {
                scan_column(e, rt).map(|(a, ty)| (KeyIdentity::Column(a), ty)).filter(|(a, _)| *a == identity)
            }),
        }
    };
    let bool_ty = TypeId::of(oids::BOOL);
    let mut derived: Vec<BoundExpr> = Vec::new();
    let mut used: Vec<usize> = Vec::new();
    let mut eq: Vec<KeyEq> = Vec::new();

    for (k, (&identity, key)) in ids.iter().zip(keys).enumerate() {
        let mut hit: Option<(usize, KeyEq)> = None;
        for (cmp, q) in &infos {
            if q.key != identity || used.contains(&q.pos) {
                continue;
            }
            match cmp {
                Cmp::Eq => {
                    if let Some(v) = coerce_value(env, &q.value, q.key_ty) {
                        hit = Some((q.pos, KeyEq::Value(v)));
                        break;
                    }
                }
                Cmp::IsNull => {
                    hit = Some((q.pos, KeyEq::IsNull));
                    break;
                }
                Cmp::AnyEq => {
                    let family = env.opclass_info(key.opclass)?.family;
                    if env.family_operators(family).iter().any(|m| m.operator == q.op && m.strategy == 3 && m.purpose == b's') {
                        hit = Some((q.pos, KeyEq::AnyOf(q.value.clone())));
                        break;
                    }
                }
                _ => {}
            }
        }
        match hit {
            Some((pos, ke)) => {
                used.push(pos);
                eq.push(ke);
            }
            None => {
                // A pattern without wildcards pins the key to one value.
                let Some(p) = prefix_of(k).filter(|p| p.exact) else { break };
                let Some(cond) = prefix_cond(&p.key, "=", &p.prefix, bool_ty) else { break };
                derived.push(cond);
                let ty = TypeId::of(oids::TEXT);
                eq.push(KeyEq::Value(BoundExpr::constant(Datum::Text(p.prefix.into()), ty)));
            }
        }
    }

    let mut lower: Option<RangeEnd> = None;
    let mut upper: Option<RangeEnd> = None;
    if let Some(&identity) = ids.get(eq.len()) {
        for (cmp, q) in &infos {
            if q.key != identity || used.contains(&q.pos) {
                continue;
            }
            match cmp {
                Cmp::Gt | Cmp::Ge if lower.is_none() => {
                    if let Some(v) = range_value(env, q) {
                        used.push(q.pos);
                        lower = Some(RangeEnd { value: v, inclusive: *cmp == Cmp::Ge });
                    }
                }
                Cmp::Lt | Cmp::Le if upper.is_none() => {
                    if let Some(v) = range_value(env, q) {
                        used.push(q.pos);
                        upper = Some(RangeEnd { value: v, inclusive: *cmp == Cmp::Le });
                    }
                }
                _ => {}
            }
        }
    }

    // The pattern qual itself stays a filter.
    let k = eq.len();
    if lower.is_none() && upper.is_none() && k < ids.len() {
        if let Some(p) = prefix_of(k).filter(|p| !p.exact) {
            let pattern = PATTERN_OPCLASSES.contains(&keys[k].opclass);
            let (ge, lt) = if pattern { ("~>=~", "~<~") } else { (">=", "<") };
            let text = |s: &str| BoundExpr::constant(Datum::Text(s.into()), TypeId::of(oids::TEXT));
            if let Some(cond) = prefix_cond(&p.key, ge, &p.prefix, bool_ty) {
                derived.push(cond);
                lower = Some(RangeEnd { value: text(&p.prefix), inclusive: true });
            }
            if let Some(end) = prefix_upper_bound(&p.prefix) {
                if let Some(cond) = prefix_cond(&p.key, lt, &end, bool_ty) {
                    derived.push(cond);
                    upper = Some(RangeEnd { value: text(&end), inclusive: false });
                }
            }
        }
    }

    if eq.is_empty() && lower.is_none() && upper.is_none() {
        return None;
    }

    used.sort_unstable();
    let mut consumed: Vec<BoundExpr> = used.iter().filter_map(|&p| quals.get(p).cloned()).collect();
    consumed.append(&mut derived);
    let remaining: Vec<BoundExpr> = quals
        .iter()
        .enumerate()
        .filter(|(p, _)| used.binary_search(p).is_err())
        .map(|(_, q)| q.clone())
        .collect();
    let eq_cols = eq.len();
    let all_value = eq.iter().all(|e| matches!(e, KeyEq::Value(_)));
    let unique_point = idx.unique
        && keys.len() == idx.n_key_columns as usize
        && eq_cols == keys.len()
        && all_value;

    Some(IndexMatch {
        index_oid: idx.oid,
        eq,
        lower,
        upper,
        consumed,
        remaining,
        unique_point,
        eq_cols,
    })
}

/// Whether the index keys, read from the start (or fully reversed), satisfy `wanted`. Key columns
/// fixed by an equality on a constant are ordered trivially and may be skipped.
fn ordering_match(env: &CatalogEnv, keys: &[IndexKey], eq: &[KeyEq], rt: u32, wanted: &[SortKeySpec], reverse: bool) -> bool {
    let mut p = 0usize;
    for w in wanted {
        let col = match scan_column(&w.expr, rt) {
            Some((col, _)) => col,
            None => return false,
        };
        let fixed = eq
            .iter()
            .zip(keys.iter())
            .any(|(e, k)| matches!(e, KeyEq::Value(_)) && k.column == Some(col));
        if fixed {
            continue;
        }
        while p < eq.len() && matches!(eq[p], KeyEq::Value(_)) {
            p += 1;
        }
        let k = match keys.get(p) {
            Some(k) => k,
            None => return false,
        };
        if k.column != Some(col) {
            return false;
        }
        let (desc, nulls_first) = if reverse {
            (!k.descending, !k.nulls_first)
        } else {
            (k.descending, k.nulls_first)
        };
        if w.using_op.as_ref().map(|o| o.op) != sort_operator(env, k, desc).map(|o| o.op) {
            return false;
        }
        if w.descending != desc || w.nulls_first != nulls_first {
            return false;
        }
        p += 1;
    }
    true
}

/// The operator a sort in the order of key `k` names: the `<` (`>` when descending) of a user operator
/// class with its own order; `None` for the order of the builtin classes.
fn sort_operator(env: &CatalogEnv, k: &IndexKey, descending: bool) -> Option<OpRef> {
    if index_am::key_rule(env, k.opclass) != Some(KeyRule::Compared) {
        return None;
    }
    let strategy = if descending { 5 } else { 1 };
    let op = env.operator_info(index_am::strategy_operator(env, k.opclass, strategy)?)?;
    let (volatility, strict) = match builtin_proc(op.proc) {
        Some(p) => (p.volatility, p.strict),
        None => env.snapshot().function(op.proc).map(|f| (f.volatility.to_types(), f.strict))?,
    };
    Some(OpRef { op: op.oid, proc: op.proc, name: op.name, volatility, strict, collation: 0 })
}

/// Scan direction under which the index provides the wanted order (forward preferred).
fn wanted_direction(
    env: &CatalogEnv,
    keys: &[IndexKey],
    eq: &[KeyEq],
    rt: u32,
    wanted: Option<&[SortKeySpec]>,
) -> Option<ScanDirection> {
    let wanted = wanted?;
    if wanted.is_empty() {
        return None;
    }
    if ordering_match(env, keys, eq, rt, wanted, false) {
        Some(ScanDirection::Forward)
    } else if ordering_match(env, keys, eq, rt, wanted, true) {
        Some(ScanDirection::Backward)
    } else {
        None
    }
}

/// The order an index scan in direction `dir` produces: the key columns in index order after the
/// `skip` leading equality-on-constant columns (constant columns are trivially ordered).
fn index_ordering(env: &CatalogEnv, keys: &[IndexKey], skip: usize, rt: u32, dir: ScanDirection, table: &TableRef) -> Vec<SortKeySpec> {
    let mut out = Vec::with_capacity(keys.len());
    for k in keys.iter().skip(skip) {
        if PATTERN_OPCLASSES.contains(&k.opclass) {
            // The order of `~<~`, which no sort asks for.
            break;
        }
        let attnum = match k.column {
            Some(a) => a,
            None => break,
        };
        let (descending, nulls_first) = match dir {
            ScanDirection::Forward => (k.descending, k.nulls_first),
            ScanDirection::Backward => (!k.descending, !k.nulls_first),
        };
        let idx0 = usize::try_from(attnum - 1).unwrap_or(0);
        let using_op = sort_operator(env, k, descending);
        if using_op.is_none() && index_am::key_rule(env, k.opclass) == Some(KeyRule::Compared) {
            // A class without the operator orders the rows, but no sort can ask for that order.
            break;
        }
        out.push(SortKeySpec {
            expr: BoundExpr::column(0, rt, attnum, col_type(table, idx0)).collated(k.entry_collation),
            descending,
            nulls_first,
            collation: k.collation,
            using_op,
        });
    }
    out
}

/// Type of attribute slot `i` (0-based) of a table reference.
fn col_type(table: &TableRef, i: usize) -> TypeId {
    table.col_types.get(i).copied().unwrap_or(TypeId::of(0))
}

/// Placeholder names of dropped attributes (PG `........pg.dropped.N........`).
fn dropped_names(ncols: usize) -> Vec<String> {
    (1..=ncols).map(|i| format!("........pg.dropped.{i}........")).collect()
}

/// Column names of a base table, by slot (dropped columns get PG's placeholder names).
fn table_names(env: &CatalogEnv, oid: Oid, ncols: usize) -> Result<Vec<String>> {
    let rel = env
        .snapshot()
        .relation(oid)
        .ok_or_else(|| PgError::internal(format!("relation {oid} is not in the catalog snapshot")))?;
    let mut names = dropped_names(ncols);
    for c in &rel.columns {
        if c.attnum >= 1 && (c.attnum as usize) <= ncols {
            names[c.attnum as usize - 1] = c.name.clone();
        }
    }
    Ok(names)
}

/// Column names of a virtual catalog relation, by slot.
fn virtual_names(oid: Oid, ncols: usize) -> Result<Vec<String>> {
    let rel = pgarbor_catalog::vrel::lookup(oid)
        .ok_or_else(|| PgError::internal(format!("virtual relation {oid} is not registered")))?;
    let sys = rel.schema()?;
    let mut names = dropped_names(ncols);
    for c in sys.columns.iter() {
        if c.attnum >= 1 && (c.attnum as usize) <= ncols {
            names[c.attnum as usize - 1] = c.name.to_string();
        }
    }
    Ok(names)
}

fn estimate(rows: f64, total_cost: f64, width: u32) -> Estimate {
    Estimate { startup_cost: 0.0, total_cost, rows: rows.max(1.0), width }
}

/// Rows an index scan reads: unique point 1; equality prefix `base * 0.005^cols`; range `1/3`;
/// no bounds (ordering only) the whole table.
fn index_rows(base: f64, m: Option<&IndexMatch>) -> f64 {
    match m {
        Some(x) if x.unique_point => 1.0,
        Some(x) if x.eq_cols > 0 => base * DEFAULT_EQ_SEL.powi(x.eq_cols as i32),
        Some(_) => base / 3.0,
        None => base,
    }
}

/// Equality hints of a virtual scan: `column = value` with the column's own type, no NULLs.
fn virtual_eq_filters(env: &CatalogEnv, quals: &[BoundExpr], rt: u32) -> Vec<(i16, BoundExpr)> {
    collect_infos(env, quals, rt, false)
        .into_iter()
        .filter(|q| q.cmp == Some(Cmp::Eq) && q.value.ty.oid == q.key_ty.oid && !q.value.is_null_const())
        .filter_map(|q| match q.key {
            KeyIdentity::Column(attnum) => Some((attnum, q.value)),
            KeyIdentity::Expression(_) => None,
        })
        .collect()
}

/// Sequential scan node over `scan`.
fn seq_scan_node(st: &PlannerState, scan: &LogicalScan, table: &TableRef, out: Vec<OutCol>, vars: Vec<BoundExpr>, base: f64) -> Result<PlanNode> {
    let ncols = out.len();
    let width = cost::output_width(&out);
    let pages = (base * f64::from(width) / 8192.0).max(1.0);
    let node = SeqScan {
        table: table.clone(),
        filter: make_and(scan.quals.clone()),
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; ncols],
        sample: match &scan.source {
            ScanSource::Sample { sample, .. } => Some(sample.clone()),
            _ => None,
        },
    };
    let mut n = st.new_node(NodeKind::SeqScan(node), out);
    n.vars = vars;
    // Read and filter every input row, but only emit the estimated matches.
    let rows = cost::estimate_scan_rows(st, scan)?;
    let total = match RelEstimate::of(st, table.oid)? {
        Some(rel) => scan_cost::sequential(&rel, &scan.quals).total,
        None => {
            let cpu = CPU_TUPLE_COST + scan.quals.len() as f64 * cost::CPU_OPERATOR_COST;
            base * cpu + pages * SEQ_PAGE_COST
        }
    };
    n.est = estimate(rows, total, width);
    Ok(n)
}

/// Plan reference to a catalog index.
pub(crate) fn index_ref(idx: &Index) -> IndexRef {
    IndexRef {
        oid: idx.oid,
        name: idx.name.clone(),
        unique: idx.unique,
        primary: idx.primary,
        nulls_not_distinct: idx.nulls_not_distinct,
        keys: idx
            .key_columns()
            .iter()
            .map(|k| IndexKeyRef { column: k.column, ty: k.type_id, descending: k.descending, nulls_first: k.nulls_first, collation: k.entry_collation })
            .collect(),
    }
}

/// Index scan node over `idx` with the chosen match (or none: an ordered full index scan).
#[allow(clippy::too_many_arguments)]
fn index_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    idx: &Index,
    m: Option<IndexMatch>,
    dir: Option<ScanDirection>,
    index_only: Option<IndexOnly>,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    base: f64,
) -> PlanNode {
    let direction = dir.unwrap_or(ScanDirection::Forward);
    let ncols = out.len();
    let width = cost::output_width(&out);
    let index = index_ref(idx);
    let leading_const = m
        .as_ref()
        .map_or(0, |x| x.eq.iter().take_while(|e| matches!(e, KeyEq::Value(_))).count());
    let ordering = index_ordering(st.ctx.env, plain_key_columns(idx), leading_const, scan.rt_index, direction, table);
    let rows = index_rows(base, m.as_ref()).max(1.0);
    let (bounds, index_cond, remaining) = match m {
        Some(mm) => (
            IndexBounds { eq: mm.eq, lower: mm.lower, upper: mm.upper },
            mm.consumed,
            mm.remaining,
        ),
        None => (IndexBounds::default(), Vec::new(), scan.quals.clone()),
    };
    let node = IndexScan {
        table: table.clone(),
        index,
        bounds,
        index_cond,
        recheck_index_cond: false,
        filter: make_and(remaining),
        direction,
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; ncols],
        index_only,
    };
    let mut n = st.new_node(NodeKind::IndexScan(node), out);
    n.vars = vars;
    mark_unread(&mut n, scan.rt_index);
    n.ordering = ordering;
    n.est = estimate(rows, rows * (RANDOM_PAGE_COST + CPU_INDEX_TUPLE_COST), width);
    n
}

/// Bitmap scan over an index of another method (`crate::bitmap`), unless switched off.
fn bitmap_path(
    st: &mut PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    out: &[OutCol],
    vars: &[BoundExpr],
    base: f64,
) -> Result<Option<PlanNode>> {
    if !st.ctx.options.enable_bitmapscan || scan.quals.is_empty() {
        return Ok(None);
    }
    crate::bitmap::bitmap_scan(st, scan, table, out, vars, base)
}

/// Pick the access path for a base-table scan (module docs).
pub fn choose_scan(
    st: &mut PlannerState,
    scan: &LogicalScan,
    wanted_order: Option<&[SortKeySpec]>,
    want_ordered_scan_for_limit: bool,
) -> Result<PlanNode> {
    choose(st, scan, wanted_order, want_ordered_scan_for_limit, false)
}

/// The path for the inner side of a nested loop, whose conditions name columns of the outer row. It runs
/// once per outer row, so an index that bounds it is used whatever one scan would cost.
pub(crate) fn choose_lookup(st: &mut PlannerState, scan: &LogicalScan) -> Result<PlanNode> {
    choose(st, scan, None, false, true)
}

/// Ranks indexes without knowing their costs: 3 for a single row, 2 for bounds, 1 for the wanted order
/// only, 0 for neither; then equality columns, a range, the wanted order, a partial index.
type Score = (u8, usize, bool, bool, bool);

/// A btree index that can serve one scan.
struct Candidate<'c> {
    idx: &'c Index,
    /// Conjuncts of the partial index predicate, which the quals imply.
    predicate: Vec<BoundExpr>,
    /// `None` when the whole index has to be read.
    m: Option<IndexMatch>,
    /// Direction in which the index gives the wanted order.
    dir: Option<ScanDirection>,
    /// The index holds everything the scan reads.
    only: Option<IndexOnly>,
    score: Score,
}

impl Candidate<'_> {
    fn bounded(&self) -> bool {
        self.m.is_some()
    }

    /// The conditions a scan of the index still has to test. The partial predicate guarantees some.
    fn left<'q>(&'q self, quals: &'q [BoundExpr]) -> impl Iterator<Item = &'q BoundExpr> {
        let left = self.m.as_ref().map_or(quals, |m| &m.remaining);
        left.iter().filter(|q| !implied_by(&self.predicate, q))
    }
}

/// The btree indexes worth a look for `scan`, newest first: PostgreSQL's order, which decides between
/// equally good ones.
fn candidates<'c>(
    st: &mut PlannerState<'c>,
    scan: &LogicalScan,
    table: Oid,
    wanted_order: Option<&[SortKeySpec]>,
    order_for_limit: bool,
) -> Result<Vec<Candidate<'c>>> {
    let env: &'c CatalogEnv = st.ctx.env;
    let rt = scan.rt_index;
    let infos = collect_infos(env, &scan.quals, rt, false);
    let mut indexes: Vec<&Index> = env.snapshot().indexes_of(table).into_iter().collect();
    indexes.sort_by_key(|i| std::cmp::Reverse(i.oid));
    let mut out = Vec::new();
    for idx in indexes {
        if idx.key_columns().iter().any(|k| index_am::is_extension_btree(env, k.opclass)) {
            continue;
        }
        let Some(usable) = index_usable(st, idx, table, rt, &scan.quals)? else { continue };
        let keys = plain_key_columns(idx);
        let m = build_match(env, idx, &usable, &scan.quals, &infos, rt, false);
        let eq: &[KeyEq] = m.as_ref().map_or(&[], |m| &m.eq);
        // A pattern operator class does not order rows as the sort operators do.
        let dir = wanted_direction(env, keys, eq, rt, wanted_order)
            .filter(|_| !keys.iter().any(|k| PATTERN_OPCLASSES.contains(&k.opclass)));
        let only = index_only(st, scan, idx, &usable.predicate);
        let rank = match &m {
            Some(m) if m.unique_point => 3,
            Some(_) => 2,
            None if dir.is_some() && order_for_limit && st.ctx.options.enable_indexscan => 1,
            None if only.is_some() || !usable.predicate.is_empty() => 0,
            None => continue,
        };
        let (eq_cols, ranged) = m.as_ref().map_or((0, false), |m| (m.eq_cols, m.lower.is_some() || m.upper.is_some()));
        let score = (rank, eq_cols, ranged, dir.is_some(), !usable.predicate.is_empty());
        out.push(Candidate { idx, predicate: usable.predicate, m, dir, only, score });
    }
    Ok(out)
}

/// What an index-only scan of `idx` would read, when that is all `scan` needs (PG `check_index_only`).
/// A column needed only for a condition that the partial `predicate` guarantees does not count.
fn index_only(st: &PlannerState, scan: &LogicalScan, idx: &Index, predicate: &[BoundExpr]) -> Option<IndexOnly> {
    if !st.ctx.options.enable_indexonlyscan || scan.with_rowid || !scan.system.is_empty() {
        return None;
    }
    let reads = scan.reads.as_ref()?;
    // Entries ordered by a function of the user are not laid out like the others.
    if idx.key_columns().iter().any(|k| index_am::key_rule(st.ctx.env, k.opclass) != Some(KeyRule::Ordered)) {
        return None;
    }
    let columns = idx.referenced_columns();
    let tested_here = !predicate.is_empty() && reads.tested_by.iter().all(|q| scan.quals.contains(q));
    let mut tested: Vec<ColumnRef> = Vec::new();
    for q in scan.quals.iter().filter(|q| !implied_by(predicate, q)) {
        q.collect_columns(0, &mut tested);
    }
    let read = reads.columns.iter().filter(|a| !(tested_here && reads.only_tested.contains(a)));
    let tested = tested.iter().filter(|c| c.rt_index == scan.rt_index).map(|c| &c.attnum);
    let covered = read.chain(tested).all(|a| columns.contains(a));
    covered.then_some(IndexOnly { columns })
}

/// Attribute number of the variable that stands for column `attnum` where an index-only scan leaves it
/// NULL. No expression names it, so a use of the column that the planner did not foresee is an error.
fn unread_attnum(attnum: i16) -> i16 {
    i16::MIN.saturating_add(attnum)
}

/// Whether `e` is a slot an index-only scan does not fill.
pub(crate) fn is_unread(e: &BoundExpr) -> bool {
    matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum < i16::MIN / 2)
}

/// Give the slots that `node`, a scan of range entry `rt`, does not fill their stand-ins.
pub(crate) fn mark_unread(node: &mut PlanNode, rt: u32) {
    let NodeKind::IndexScan(IndexScan { index_only: Some(only), .. }) = &node.kind else { return };
    for (attnum, var) in (1i16..).zip(node.vars.iter_mut()) {
        if !only.columns.contains(&attnum) {
            *var = BoundExpr::column(0, rt, unread_attnum(attnum), var.ty);
        }
    }
}

/// Make `exprs`, which pass on a whole row, name the unfilled slots of the input `vars` as it does.
pub(crate) fn name_unread(exprs: &mut [BoundExpr], vars: &[BoundExpr]) {
    let unread: Vec<(u32, i16)> = vars.iter().filter(|v| is_unread(v)).filter_map(column_of).collect();
    if unread.is_empty() {
        return;
    }
    for e in exprs {
        let ExprKind::Column(c) = &e.kind else { continue };
        let slot = unread_attnum(c.attnum);
        if c.levels_up == 0 && c.attnum > 0 && unread.contains(&(c.rt_index, slot)) {
            *e = BoundExpr::column(0, c.rt_index, slot, e.ty);
        }
    }
}

fn column_of(e: &BoundExpr) -> Option<(u32, i16)> {
    if let ExprKind::Column(c) = &e.kind { Some((c.rt_index, c.attnum)) } else { None }
}

/// The ways to read a table.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Seq,
    Index,
    Bitmap,
}

/// The cheapest way to read the table and the index it uses (PG `add_path`, `choose_bitmap_and`). One that is
/// switched off is the last resort. A scan in index order saves the sort that `ordered` says the others
/// need.
fn cheapest(options: &PlanOptions, rel: &RelEstimate, all: &[Candidate], quals: &[BoundExpr], ordered: bool) -> (Way, usize) {
    let rows = rel.rows(quals);
    let sort = |c: Cost| if ordered { c.sorted(rows) } else { c };
    let mut best = (!options.enable_seqscan, sort(scan_cost::sequential(rel, quals)), Way::Seq, 0);
    let mut offer = |disabled: bool, cost: Cost, way: Way, i: usize| {
        if disabled < best.0 || (disabled == best.0 && cost.replaces(best.1)) {
            best = (disabled, cost, way, i);
        }
    };
    let mut bitmap: Option<(Cost, usize)> = None;
    for (i, c) in all.iter().enumerate() {
        let search = scan_cost::btree_search(rel, c.idx, &c.predicate, c.m.as_ref());
        let index = scan_cost::index_scan(rel, &search, c.left(quals), c.only.is_some());
        offer(!options.enable_indexscan, if c.dir.is_some() { index } else { sort(index) }, Way::Index, i);
        if c.bounded() || !c.predicate.is_empty() {
            let cost = scan_cost::bitmap_scan(rel, &search, quals);
            if bitmap.is_none_or(|(least, _)| cost.total < least.total) {
                bitmap = Some((cost, i));
            }
        }
    }
    if let Some((cost, i)) = bitmap {
        offer(!options.enable_bitmapscan, sort(cost), Way::Bitmap, i);
    }
    (best.2, best.3)
}

/// Bitmap scan over the range of a btree index: the rowids first, then the rows in physical order.
#[allow(clippy::too_many_arguments)]
fn btree_bitmap_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    idx: &Index,
    predicate: &[BoundExpr],
    m: IndexMatch,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    (rel, search): (&RelEstimate, &IndexSearch),
) -> PlanNode {
    let mut recheck = m.consumed.clone();
    recheck.extend(predicate.iter().filter(|p| !implied_by(&m.consumed, p)).cloned());
    // A row that passes the recheck passes every condition the recheck implies.
    let filter: Vec<BoundExpr> = m
        .remaining
        .into_iter()
        .filter(|q| q.volatility() != Volatility::Immutable || !implied_by(&recheck, q))
        .collect();
    let mut source = st.new_node(
        NodeKind::BitmapIndexScan(BitmapIndexScan {
            table: table.clone(),
            index: index_ref(idx),
            probes: Vec::new(),
            bounds: Some(IndexBounds { eq: m.eq, lower: m.lower, upper: m.upper }),
            index_cond: m.consumed,
        }),
        crate::bitmap::bitmap_out(),
    );
    source.vars = vars.clone();
    source.est = Estimate { startup_cost: 0.0, total_cost: search.cost.total, rows: search.rows, width: 0 };
    let total = scan_cost::bitmap_scan(rel, search, &scan.quals);
    let width = cost::output_width(&out);
    let node = BitmapHeapScan {
        table: table.clone(),
        source,
        recheck,
        filter: make_and(filter),
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; out.len()],
    };
    let mut n = st.new_node(NodeKind::BitmapHeapScan(Box::new(node)), out);
    n.vars = vars;
    n.est = Estimate { startup_cost: total.startup, total_cost: total.total, rows: rel.rows(&scan.quals), width };
    n
}

fn choose(
    st: &mut PlannerState,
    scan: &LogicalScan,
    wanted_order: Option<&[SortKeySpec]>,
    want_ordered_scan_for_limit: bool,
    lookup: bool,
) -> Result<PlanNode> {
    let (table, is_virtual) = match &scan.source {
        ScanSource::Table { table, is_virtual } => (table, *is_virtual),
        ScanSource::Sample { table, .. } => (table, false),
        _ => return Err(PgError::internal("access path selection needs a base table scan")),
    };
    let rt = scan.rt_index;
    let ncols = table.ncols as usize;
    let names = if is_virtual && st.ctx.env.snapshot().sequence(table.oid).is_some() {
        // `SELECT * FROM seq` (sequence.c): last_value, log_cnt, is_called.
        vec!["last_value".to_string(), "log_cnt".to_string(), "is_called".to_string()]
    } else if is_virtual {
        virtual_names(table.oid, ncols)?
    } else {
        table_names(st.ctx.env, table.oid, ncols)?
    };
    let out: Vec<OutCol> = names
        .into_iter()
        .enumerate()
        .map(|(i, name)| OutCol { name, ty: col_type(table, i) })
        .collect();
    let vars: Vec<BoundExpr> = out
        .iter()
        .enumerate()
        .map(|(i, c)| BoundExpr::column(0, rt, (i + 1) as i16, c.ty))
        .collect();
    let base = if is_virtual { cost::VIRTUAL_REL_ROWS } else { cost::table_rows(st, scan)? };
    let quals = &scan.quals;

    if matches!(scan.source, ScanSource::Sample { .. }) {
        return seq_scan_node(st, scan, table, out, vars, base);
    }

    if is_virtual {
        let width = cost::output_width(&out);
        let node = VirtualScan {
            table: table.clone(),
            eq_filters: virtual_eq_filters(st.ctx.env, quals, rt),
            filter: make_and(quals.clone()),
        };
        let mut n = st.new_node(NodeKind::VirtualScan(node), out);
        n.vars = vars;
        // Virtual relations retain their fixed cardinality. Applying table
        // selectivity here also changes which side of catalog joins builds.
        n.est = estimate(base, base * CPU_TUPLE_COST, width);
        return Ok(n);
    }

    let mut all = candidates(st, scan, table.oid, wanted_order, want_ordered_scan_for_limit)?;
    // A btree that bounds the scan wins; one that would only provide the order does not.
    if !all.iter().any(Candidate::bounded) {
        if let Some(n) = bitmap_path(st, scan, table, &out, &vars, base)? {
            return Ok(n);
        }
    }
    let options = &st.ctx.options;
    let rel = RelEstimate::of(st, table.oid)?.filter(|_| !lookup);
    let by_score = (0..all.len()).rev().max_by_key(|&i| all[i].score).filter(|&i| all[i].score.0 > 0);
    let (way, i) = match (&rel, by_score) {
        // The rows are wanted early.
        (Some(_), Some(i)) if want_ordered_scan_for_limit && options.enable_indexscan && all[i].dir.is_some() => (Way::Index, i),
        (Some(rel), _) if !all.is_empty() => cheapest(options, rel, &all, quals, wanted_order.is_some_and(|w| !w.is_empty())),
        (None, Some(i)) if options.enable_indexscan => (Way::Index, i),
        _ => (Way::Seq, 0),
    };
    if way == Way::Seq || i >= all.len() {
        return seq_scan_node(st, scan, table, out, vars, base);
    }
    let c = all.swap_remove(i);
    let search = rel.as_ref().map(|r| scan_cost::btree_search(r, c.idx, &c.predicate, c.m.as_ref()));
    if let (Way::Bitmap, Some(rel), Some(search)) = (way, &rel, &search) {
        let m = c.m.unwrap_or_else(|| IndexMatch::whole(c.idx, quals));
        return Ok(btree_bitmap_node(st, scan, table, c.idx, &c.predicate, m, out, vars, (rel, search)));
    }
    let cost = rel.as_ref().zip(search.as_ref()).map(|(rel, search)| scan_cost::index_scan(rel, search, c.left(quals), c.only.is_some()));
    // A condition the partial predicate already guarantees needs no filter. Rows that will be locked or
    // changed keep it, since it is rechecked against newer row versions.
    let Candidate { idx, predicate, mut m, dir, only, .. } = c;
    let rows = cost::estimate_scan_rows(st, scan)?;
    let mut scan = scan.clone();
    if !scan.with_rowid && !predicate.is_empty() {
        match &mut m {
            Some(m) => m.remaining.retain(|q| !implied_by(&predicate, q)),
            None => scan.quals.retain(|q| !implied_by(&predicate, q)),
        }
    }
    let mut n = index_scan_node(st, &scan, table, idx, m, dir, only, out, vars, base);
    if let Some(c) = cost {
        n.est = Estimate { startup_cost: c.startup, total_cost: c.total, rows, width: n.est.width };
    }
    Ok(n)
}

/// Result of matching quals against one index (exposed for the join planner's parameterized
/// inner-index lookups, which calls it with `outer_params` quals pre-bound).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexMatch {
    pub index_oid: pgarbor_common::Oid,
    /// Equality conditions on the leading key prefix (value expressions).
    pub eq: Vec<crate::plan::KeyEq>,
    pub lower: Option<crate::plan::RangeEnd>,
    pub upper: Option<crate::plan::RangeEnd>,
    /// Conjuncts consumed by the index.
    pub consumed: Vec<BoundExpr>,
    /// Conjuncts left for the filter.
    pub remaining: Vec<BoundExpr>,
    /// Whole unique index covered by equalities (<= 1 row).
    pub unique_point: bool,
    /// Number of equality-covered key columns.
    pub eq_cols: usize,
}

impl IndexMatch {
    /// The whole of `idx`, with every condition left to test.
    fn whole(idx: &Index, quals: &[BoundExpr]) -> IndexMatch {
        IndexMatch {
            index_oid: idx.oid,
            eq: Vec::new(),
            lower: None,
            upper: None,
            consumed: Vec::new(),
            remaining: quals.to_vec(),
            unique_point: false,
            eq_cols: 0,
        }
    }
}

/// Match `quals` against index `index_oid` of table `table_oid` for range-table entry `rt_index`.
/// `None` when nothing matches. Pure function over the catalog snapshot (`st.ctx.env`).
pub fn match_index(
    st: &mut PlannerState,
    table_oid: pgarbor_common::Oid,
    rt_index: u32,
    index_oid: pgarbor_common::Oid,
    quals: &[BoundExpr],
) -> Result<Option<IndexMatch>> {
    let env = st.ctx.env;
    let idx = match env.snapshot().index(index_oid) {
        Some(idx) => idx,
        None => return Ok(None),
    };
    let Some(usable) = index_usable(st, idx, table_oid, rt_index, quals)? else {
        return Ok(None);
    };
    let infos = collect_infos(env, quals, rt_index, false);
    Ok(build_match(env, idx, &usable, quals, &infos, rt_index, false))
}

/// Best equality-lookup index for a join inner side: given equi-join conjuncts `inner.col = outer_expr`
/// (`outer_exprs` are bind-time expressions over the outer relations, to become `OuterRef` parameters),
/// find a btree index of the inner table whose leading key columns are all covered. Returns the index
/// match with `eq` values referring to the outer expressions (the join planner rewrites them to
/// `OuterRef`s).
pub fn find_param_index(
    st: &mut PlannerState,
    table_oid: pgarbor_common::Oid,
    rt_index: u32,
    equi_quals: &[BoundExpr],
) -> Result<Option<IndexMatch>> {
    let env = st.ctx.env;
    let infos: Vec<QualInfo> = collect_infos(env, equi_quals, rt_index, true)
        .into_iter()
        .filter(|q| q.cmp == Some(Cmp::Eq))
        .collect();
    let mut best: Option<IndexMatch> = None;
    for idx in env.snapshot().indexes_of(table_oid) {
        if idx.key_columns().iter().any(|k| pgarbor_catalog::index_am::is_extension_btree(env, k.opclass)) {
            continue;
        }
        let Some(usable) = index_usable(st, idx, table_oid, rt_index, equi_quals)? else { continue };
        let m = match build_match(env, idx, &usable, equi_quals, &infos, rt_index, true) {
            Some(m) if m.eq.iter().all(|e| matches!(e, KeyEq::Value(_))) && m.eq_cols > 0 => m,
            _ => continue,
        };
        let better = match &best {
            None => true,
            Some(b) => (m.unique_point, m.eq_cols) > (b.unique_point, b.eq_cols),
        };
        if better {
            best = Some(m);
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    #[test]
    fn pattern_prefixes_and_their_bounds() {
        let prefix = |op, pattern| super::pattern_prefix(op, pattern);
        assert_eq!(prefix("~~", "ab%"), Some(("ab".to_string(), false)));
        assert_eq!(prefix("~~", "a\\%b"), Some(("a%b".to_string(), true)));
        assert_eq!(prefix("~~", "%ab"), None);
        assert_eq!(prefix("~", "^abc*"), Some(("ab".to_string(), false)));
        assert_eq!(prefix("~", "^ab$"), Some(("ab".to_string(), true)));
        assert_eq!(prefix("~", "^ab|cd"), None);
        assert_eq!(super::prefix_upper_bound("ab"), Some("ac".to_string()));
        assert_eq!(super::prefix_upper_bound("a\u{10FFFF}"), Some("b".to_string()));
    }

    use super::*;
    use crate::context::PlanContext;
    use crate::context::PlanOptions;
    use crate::plan::SortKeySpec;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
    use pgarbor_catalog::model::relation::Persistence;
    use pgarbor_catalog::{testing, RelKind};
    use pgarbor_common::MemKv;
    use pgarbor_sql::ir::{OpExpr, OpRef};

    /// `public.t(id int4, a int4, b int4, c text)` with unique `t_pkey(id)`, `t_a(a)`, `t_a_b(a, b)`.
    fn fixture() -> Result<(MemKv, CatalogEnv, Oid)> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "t".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![
                ColumnSpec::new("id", TypeId::INT4),
                ColumnSpec::new("a", TypeId::INT4),
                ColumnSpec::new("b", TypeId::INT4),
                ColumnSpec::new("c", TypeId::TEXT),
            ],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let mut tbl: Option<Oid> = None;
        let (_r, mut env) = testing::run(&mut kv, &env, |t| {
            tbl = t.create_table(&spec)?.map(|c| c.table);
            Ok(())
        })?;
        let tbl = tbl.ok_or_else(|| PgError::internal("fixture table was not created"))?;
        let indexes: Vec<(&str, Vec<&str>, bool)> = vec![
            ("t_pkey", vec!["id"], true),
            ("t_a", vec!["a"], false),
            ("t_a_b", vec!["a", "b"], false),
        ];
        for (name, cols, unique) in indexes {
            let keys: Vec<IndexKeySpec> = cols
                .iter()
                .map(|c| IndexKeySpec {
                    column: Some(c.to_string()),
                    expr: None,
                    expr_func_name: None,
                    expr_type: None,
                    opclass: None,
                    collation: None,
                    descending: false,
                    nulls_first: None,
                })
                .collect();
            let ispec = IndexSpec {
                user_am: 0,
                table: tbl,
                name: Some(name.to_string()),
                unique,
                nulls_not_distinct: false,
                method: IndexMethod::Btree,
                keys,
                include: Vec::new(),
                predicate: None,
                options: Vec::new(),
                if_not_exists: false,
                concurrently: false,
                only: false,
            };
            let (_r, next) = testing::run(&mut kv, &env, |t| t.create_index(&ispec).map(|_| ()))?;
            env = next;
        }
        Ok((kv, env, tbl))
    }

    fn index_oid(env: &CatalogEnv, tbl: Oid, name: &str) -> Option<Oid> {
        env.snapshot().indexes_of(tbl).iter().find(|i| i.name == name).map(|i| i.oid)
    }

    fn col(attnum: i16, ty: TypeId) -> BoundExpr {
        BoundExpr::column(0, 1, attnum, ty)
    }

    #[test]
    fn expression_key_identity_is_distinct_from_system_attributes() {
        assert_ne!(KeyIdentity::Expression(0), KeyIdentity::Column(-1));
        assert!(scan_column(&col(-1, TypeId::of(oids::TID)), 1).is_none());
    }

    fn int4(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn op(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let operator = pgarbor_types::catalog_data::operators_named(name)
            .find(|o| o.left == l.ty.oid && o.right == r.ty.oid)
            .expect("builtin comparison in test fixture");
        BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef { op: operator.oid, proc: operator.proc, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 },
                args: vec![l, r],
            })),
            TypeId::BOOL,
        )
    }

    fn table_scan(tbl: Oid, quals: Vec<BoundExpr>) -> LogicalScan {
        LogicalScan {
            rt_index: 1,
            source: ScanSource::Table {
                table: TableRef {
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                    oid: tbl,
                    schema: "public".to_string(),
                    name: "t".to_string(),
                    alias: "t".to_string(),
                    ncols: 4,
                    col_types: vec![TypeId::INT4, TypeId::INT4, TypeId::INT4, TypeId::TEXT],
                },
                is_virtual: false,
            },
            quals,
            with_rowid: false, system: Vec::new(), reads: None,
        }
    }

    fn ctx_for(env: &CatalogEnv, options: PlanOptions) -> PlanContext<'_> {
        PlanContext { env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default() }
    }

    fn index_scan_of(node: &PlanNode) -> Result<&IndexScan> {
        match &node.kind {
            NodeKind::IndexScan(s) => Ok(s),
            _ => Err(PgError::internal("test expected an IndexScan node")),
        }
    }

    #[test]
    fn primary_key_equality_is_unique_point() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions::default());
        let mut st = PlannerState::new(&ctx);
        let quals = vec![op("=", col(1, TypeId::INT4), int4(5))];
        let scan = table_scan(tbl, quals.clone());
        let node = choose_scan(&mut st, &scan, None, false)?;
        let s = index_scan_of(&node)?;
        assert_eq!(s.index.name, "t_pkey");
        assert_eq!(s.bounds.eq, vec![KeyEq::Value(int4(5))]);
        assert!(s.filter.is_none());
        let pk = index_oid(&env, tbl, "t_pkey").ok_or_else(|| PgError::internal("no t_pkey"))?;
        let m = match_index(&mut st, tbl, 1, pk, &quals)?.ok_or_else(|| PgError::internal("no match"))?;
        assert!(m.unique_point);
        Ok(())
    }

    #[test]
    fn range_bounds_on_indexed_column() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
        let mut st = PlannerState::new(&ctx);
        let quals = vec![op(">", col(2, TypeId::INT4), int4(3)), op("<=", col(2, TypeId::INT4), int4(10))];
        let scan = table_scan(tbl, quals);
        let node = choose_scan(&mut st, &scan, None, false)?;
        let s = index_scan_of(&node)?;
        assert!(s.index.name == "t_a" || s.index.name == "t_a_b");
        assert_eq!(s.bounds.lower, Some(RangeEnd { value: int4(3), inclusive: false }));
        assert_eq!(s.bounds.upper, Some(RangeEnd { value: int4(10), inclusive: true }));
        assert!(s.bounds.eq.is_empty());
        assert!(s.filter.is_none());
        Ok(())
    }

    #[test]
    fn composite_prefix_equality_then_range() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
        let mut st = PlannerState::new(&ctx);
        let quals = vec![op("=", col(2, TypeId::INT4), int4(1)), op(">", col(3, TypeId::INT4), int4(2))];
        let scan = table_scan(tbl, quals);
        let node = choose_scan(&mut st, &scan, None, false)?;
        let s = index_scan_of(&node)?;
        assert_eq!(s.index.name, "t_a_b");
        assert_eq!(s.bounds.eq, vec![KeyEq::Value(int4(1))]);
        assert_eq!(s.bounds.lower, Some(RangeEnd { value: int4(2), inclusive: false }));
        Ok(())
    }

    #[test]
    fn init_plan_output_is_an_index_value_but_a_correlated_sub_plan_is_not() {
        let sub = |args: Vec<BoundExpr>| {
            let sub = pgarbor_sql::ir::SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args,
                use_hash: false,
            };
            BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), TypeId::INT4)
        };
        assert!(value_ok(&sub(Vec::new()), 1, false));
        assert!(!value_ok(&sub(vec![int4(1)]), 1, false));
    }

    #[test]
    fn non_prefix_column_uses_seq_scan() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions::default());
        let mut st = PlannerState::new(&ctx);
        let scan = table_scan(tbl, vec![op("=", col(3, TypeId::INT4), int4(2))]);
        let node = choose_scan(&mut st, &scan, None, false)?;
        assert!(matches!(node.kind, NodeKind::SeqScan(_)));
        Ok(())
    }

    #[test]
    fn int8_constant_on_int4_key_is_cast_to_key_type() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
        let mut st = PlannerState::new(&ctx);
        let int8 = BoundExpr::constant(Datum::Int8(5), TypeId::INT8);
        let scan = table_scan(tbl, vec![op("=", col(2, TypeId::INT4), int8)]);
        let node = choose_scan(&mut st, &scan, None, false)?;
        let s = index_scan_of(&node)?;
        match s.bounds.eq.first() {
            Some(KeyEq::Value(v)) => {
                assert!(matches!(v.kind, ExprKind::Cast(_)));
                assert_eq!(v.ty.oid, oids::INT4);
            }
            _ => return Err(PgError::internal("expected a value equality")),
        }
        Ok(())
    }

    #[test]
    fn order_by_desc_with_limit_scans_backward() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions::default());
        let mut st = PlannerState::new(&ctx);
        let wanted = vec![SortKeySpec {
            expr: col(2, TypeId::INT4),
            descending: true,
            nulls_first: true,
            collation: 0,
            using_op: None,
        }];
        let scan = table_scan(tbl, Vec::new());
        let node = choose_scan(&mut st, &scan, Some(&wanted), true)?;
        let s = index_scan_of(&node)?;
        assert_eq!(s.direction, ScanDirection::Backward);
        assert!(s.filter.is_none());
        assert_eq!(s.index.keys.first().and_then(|k| k.column), Some(2));
        Ok(())
    }

    /// PostgreSQL 18.6 on a table that was never counted: a condition on a plain index reads a bitmap, one
    /// row by its primary key does not.
    #[test]
    fn many_expected_rows_are_read_through_a_bitmap() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions::default());
        let mut st = PlannerState::new(&ctx);
        let quals = vec![op(">", col(2, TypeId::INT4), int4(3))];
        let node = choose_scan(&mut st, &table_scan(tbl, quals.clone()), None, false)?;
        let NodeKind::BitmapHeapScan(heap) = &node.kind else {
            return Err(PgError::internal("expected a bitmap heap scan"));
        };
        assert_eq!((&heap.recheck, &heap.filter), (&quals, &None));
        let NodeKind::BitmapIndexScan(search) = &heap.source.kind else {
            return Err(PgError::internal("expected a bitmap index scan"));
        };
        assert!(search.probes.is_empty());
        let lower = search.bounds.as_ref().and_then(|b| b.lower.clone());
        assert_eq!(lower, Some(RangeEnd { value: int4(3), inclusive: false }));
        assert_eq!(search.index_cond, quals);
        let by_key = table_scan(tbl, vec![op("=", col(1, TypeId::INT4), int4(5))]);
        assert!(matches!(choose_scan(&mut st, &by_key, None, false)?.kind, NodeKind::IndexScan(_)));
        Ok(())
    }

    #[test]
    fn index_scans_disabled_uses_seq_scan() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let options = PlanOptions { enable_indexscan: false, enable_bitmapscan: false, ..PlanOptions::default() };
        let ctx = ctx_for(&env, options);
        let mut st = PlannerState::new(&ctx);
        let scan = table_scan(tbl, vec![op("=", col(1, TypeId::INT4), int4(5))]);
        let node = choose_scan(&mut st, &scan, None, false)?;
        assert!(matches!(node.kind, NodeKind::SeqScan(_)));
        Ok(())
    }

    #[test]
    fn param_index_lookup_on_outer_column() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions::default());
        let mut st = PlannerState::new(&ctx);
        let outer = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let quals = vec![op("=", col(2, TypeId::INT4), outer.clone())];
        let m = find_param_index(&mut st, tbl, 1, &quals)?.ok_or_else(|| PgError::internal("no param index"))?;
        assert_eq!(m.eq_cols, 1);
        assert_eq!(m.eq, vec![KeyEq::Value(outer)]);
        assert!(m.lower.is_none() && m.upper.is_none());
        Ok(())
    }
}
