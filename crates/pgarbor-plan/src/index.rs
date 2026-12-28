//! Access path selection for base tables: seq scan vs btree index scan (PLN-05). PG references:
//! `optimizer/path/indxpath.c` (`create_index_paths`, `match_clause_to_index`,
//! `match_clause_to_indexcol`, `build_index_paths`, `index_pathkeys_are_useful`),
//! `optimizer/path/pathkeys.c` (`build_index_pathkeys`), `plancat.c` (`get_relation_info`),
//! `access/nbtree/nbtutils.c` (`_bt_preprocess_keys` for range/equality combination rules).
//!
//! ## `choose_scan(st, scan, wanted)`
//! Input: a [`LogicalScan`] over `ScanSource::Table` (virtual relations: `VirtualScan` with
//! `eq_filters` for `col = const` conjuncts, no indexes), its `quals`, and what the nodes above want of its rows
//! ([`Wanted`]: an order, and how many of them).
//! Output: a `PlanNode` of kind `SeqScan` or `IndexScan` (bind-time exprs; `needed` = all true until
//! setrefs narrows it).
//!
//! ### Qual matching (a conjunct matches key column `k` of btree index `I` when)
//! * shape `key OP value` or `value OP key` (commute with the operator's commutator for the second form),
//!   `OP` one of `=`, `<`, `<=`, `>`, `>=` (by operator name AND being a btree comparison operator of
//!   the key's type family), also `key = ANY(array)` / `key IN (...)` (ScalarArrayOp `use_or`, any array-valued expression, so parameters too), `key IS
//!   [NOT] NULL`, `key = a OR key = b` (as `key = ANY ('{a,b}')`), and for a boolean key `key`, `NOT key`, `key IS TRUE`,
//!   `key IS FALSE`;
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
//! * Every conjunct that matches a key column is an index condition ([`build_match`]). An equality on each column of
//!   a leading prefix, then the first `lower` and `upper` end or `IS NOT NULL` on the next one, bound the range that
//!   is read; the others are tested on its entries (`IndexScan::tested`).
//! * Partial indexes (`Index::predicate`): usable when the quals imply the predicate (`crate::predicate`).
//! * Only `valid` btree indexes.
//!
//! ### Choice
//! 1. [`candidates`]: every index with a matching qual, one whose predicate the quals imply, one that holds
//!    every column the scan needs ([`index_only`]), and one that gives the wanted order in either direction.
//! 2. [`best_way`] compares their costs (`crate::scan_cost`), as a plain, index-only or bitmap scan (which may
//!    combine several indexes of any method, `crate::bitmap_paths`), with each other, with a look-up by ctid
//!    (`crate::tid`) and with a sequential scan, each with the sort, grouping and limit above it (`crate::wanted`). A
//!    way that is switched off is used for want of another.
//! 3. The inner side of a nested loop ([`Wanted::loops`]) is any of these but a scan of the whole table.
//!
//! ## Output node details
//! `IndexScan.index_cond` lists the consumed conjuncts (EXPLAIN `Index Cond`), `filter` the rest;
//! `recheck_index_cond = false` for exact bounds. `ordering` of the node is set from the index keys
//! (for the equality-prefix columns the remaining order columns) so `sort_limit` can skip a Sort.
use pgarbor_catalog::index_am::{self, builtin_opclass, KeyRule};
use pgarbor_catalog::model::{IndexKey, IndexMethod};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use crate::proof::implied;
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_sql::ir::{
    ArrayExpr, BoolOp, BoolTestKind, BoundExpr, CastExpr, CoercionForm, ColumnRef, ExprKind, OpExpr, OpRef, RowCompare, RowCompareKind, ScalarArrayOp, BoolExpr, CaseArm, CaseExpr,
    SubLinkKind,
};
use pgarbor_types::cast::{find_cast, plan_cast, CastPathway, CastPlan, CastStep};
use pgarbor_types::catalog_data::{builtin_proc, operators_named, CastContext, Volatility};
use pgarbor_types::array::subscript::construct;
use pgarbor_types::registry::{array_type_of, element_type_of};
use pgarbor_types::text::collate::TextOrder;
use pgarbor_types::datum::Inet;
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};

use crate::bitmap::{self, commuted as commuted_op, key_expr, Direct};
use crate::bitmap_paths::{self, Path};
use crate::context::{PlanOptions, PlannerState};
use crate::cost;
use crate::logical::{LogicalScan, ScanSource};
use crate::plan::{
    Estimate, IndexBounds, IndexKeyRef, IndexOnly, IndexRef, IndexScan, KeyEq, NodeKind, OutCol, PlanNode, RangeEnd,
    ScanDirection, SeqScan, SortKeySpec, TableRef, TidSearch, TidTest, VirtualScan,
};
use crate::qual_order::{in_order, may_go_first};
use crate::relstats::RelEstimate;
use crate::scan_cost::{self, Cost};
use crate::simplify::{make_and, simplify_expr, split_conjuncts};
use crate::tid;
use crate::paths;
use crate::wanted::Wanted;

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
    /// `key IS NOT NULL`.
    NotNull,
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
    /// Type of the key side as the operator sees it: `col::bpchar` is a relabel of a text column, and the
    /// operator (`bpchar = bpchar`) belongs to another operator family than `text = text`.
    operand: Oid,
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
    /// The condition as an index has it: the key on the left.
    cond: BoundExpr,
    /// `cond` says all that the conjunct does. PostgreSQL still filters by one that is only implied by it.
    exact: bool,
}

/// `text_pattern_ops`, `varchar_pattern_ops`, `bpchar_pattern_ops` of btree.
const PATTERN_OPCLASSES: [Oid; 3] = [4217, 4218, 4219];
/// The `C` and `POSIX` collations.
const C_COLLATIONS: [Oid; 2] = [950, 951];

/// The comparison `q` makes in the operator class of `key`, `None` when its operator is not in the
/// operator family or compares under another collation (PG `match_opclause_to_indexcol`,
/// `IndexCollMatchesExprColl`).
fn key_cmp(env: &CatalogEnv, q: &QualInfo, key: &IndexKey, column_collation: Option<Oid>) -> Option<Cmp> {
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
fn added_member_cmp(env: &CatalogEnv, q: &QualInfo, opclass: Oid) -> Option<Cmp> {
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
    /// Position of the qual.
    pos: usize,
    /// The column or expression side of the pattern qual.
    key: BoundExpr,
    prefix: String,
    exact: bool,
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
fn prefix_bounds(env: &CatalogEnv, quals: &[BoundExpr], key: &IndexKey, key_of: &KeyOf<'_>) -> Vec<PrefixBounds> {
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
fn builtin_op(name: &str, ty: Oid) -> Option<OpRef> {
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
fn or_equal(env: &CatalogEnv, op: &OpRef, cmp: Cmp, key: &IndexKey) -> Option<OpRef> {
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
fn prefix_cond(key: &BoundExpr, name: &str, value: &BoundExpr) -> Option<BoundExpr> {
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
    if !equalities && !(is_integer(elem_type) && constants.is_some()) {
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
fn classify(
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
            let resized = is_integer(elem_type) && is_integer(key_ty.oid) && matches!(s.right.kind, ExprKind::Const(_));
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
            if !is_integer(elem_type) || !is_integer(key_ty.oid) {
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

fn is_integer(oid: Oid) -> bool {
    matches!(oid, oids::INT2 | oids::INT4 | oids::INT8)
}

/// A constant array of integers as one of the key's integer type, without the values the key cannot hold, which no
/// row equals. Any other array is returned as it is.
fn resized_array(env: &CatalogEnv, value: &BoundExpr, key: Oid) -> Option<BoundExpr> {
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
/// `compare(j, e)` is how `e` compares key column `j`. Pairs that are no such comparison end the condition, which then
/// also holds for rows that are equal up to there.
fn row_range(
    env: &CatalogEnv,
    keys: &[IndexKey],
    k: usize,
    pos: usize,
    q: &BoundExpr,
    compare: &dyn Fn(usize, &BoundExpr) -> Option<(Cmp, QualInfo)>,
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
        let mut found: Vec<(usize, bool, Vec<(BoundExpr, Test)>)> = Vec::new();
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

/// The order an index scan in direction `dir` produces: the key columns in index order after the
/// `skip` leading equality-on-constant columns (constant columns are trivially ordered). `exprs` are the keys as
/// [`Usable`] has them. A key expression goes by the name it has in `wanted`, whose expressions `simplified` has in
/// the form of the keys.
fn index_ordering(
    env: &CatalogEnv,
    keys: &[IndexKey],
    exprs: &[Option<BoundExpr>],
    skip: usize,
    rt: u32,
    dir: ScanDirection,
    table: &TableRef,
    wanted: &[SortKeySpec],
    simplified: &[BoundExpr],
) -> Vec<SortKeySpec> {
    let mut out = Vec::with_capacity(keys.len());
    for (k, expr) in keys.iter().zip(exprs).skip(skip) {
        if PATTERN_OPCLASSES.contains(&k.opclass) {
            // The order of `~<~`, which no sort asks for.
            break;
        }
        let expr = match (k.column, expr) {
            (Some(attnum), _) => {
                let idx0 = usize::try_from(attnum - 1).unwrap_or(0);
                BoundExpr::column(0, rt, attnum, col_type(table, idx0)).collated(k.entry_collation)
            }
            (None, Some(expr)) => {
                let is_key = |s: &BoundExpr| s.ty == expr.ty && s.collation == k.entry_collation && strip_collate(s) == strip_collate(expr);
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

/// Type of attribute slot `i` (0-based) of a table reference.
/// PG `fix_indexqual_operand`: strip binary-compatible implicit relabeling from an index key operand
/// so `Index Cond` prints `(b = '12345'::text)` instead of `((b)::text = '12345'::text)`.
fn fix_indexqual_operand(mut cond: BoundExpr) -> BoundExpr {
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

pub(crate) fn estimate(rows: f64, total_cost: f64, width: u32) -> Estimate {
    Estimate { startup_cost: 0.0, total_cost, rows: rows.max(1.0), width }
}

/// Rows an index scan reads: unique point 1; equality prefix `base * 0.005^cols`; range `1/3`;
/// no bounds (ordering only) the whole table.
fn index_rows(base: f64, m: Option<&IndexMatch>) -> f64 {
    match m {
        Some(x) if x.unique_point => 1.0,
        Some(x) if x.eq_cols > 0 => base * DEFAULT_EQ_SEL.powi(x.eq_cols as i32),
        Some(x) if x.narrows() => base / 3.0,
        _ => base,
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
        filter: make_and(in_order(st, &scan.policies, scan.quals.clone())),
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; ncols],
        sample: match &scan.source {
            ScanSource::Sample { sample, .. } => Some(sample.clone()),
            _ => None,
        },
        tid: None,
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

/// Scan node for `TABLESAMPLE`, costed per PG 18.7 `cost_samplescan` (`costsize.c:370`) with
/// `system_samplescangetsamplesize` (`system.c:88`) and `bernoulli_samplescangetsamplesize`
/// (`bernoulli.c:86`).
fn sample_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    sample: &pgarbor_sql::ir::TableSample,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    base: f64,
) -> Result<PlanNode> {
    let mut n = seq_scan_node(st, scan, table, out, vars, base)?;
    let rel = RelEstimate::of(st, table.oid)?;
    let (rel_pages, rel_tuples) = match &rel {
        Some(r) => (r.pages, r.tuples),
        None => ((base * f64::from(n.est.width) / 8192.0).max(1.0), base),
    };
    let samplefract = match sample.method {
        pgarbor_sql::ir::SampleMethod::System | pgarbor_sql::ir::SampleMethod::Bernoulli => {
            match strip_relabel(&sample.percent).kind {
                ExprKind::Const(Datum::Float4(v)) if v.is_finite() && (0.0..=100.0).contains(&v) => f64::from(v) / 100.0,
                ExprKind::Const(Datum::Float8(v)) if v.is_finite() && (0.0..=100.0).contains(&v) => v / 100.0,
                _ => 0.1,
            }
        }
        pgarbor_sql::ir::SampleMethod::SystemRows | pgarbor_sql::ir::SampleMethod::SystemTime => 0.1,
    };
    let is_bernoulli = sample.method == pgarbor_sql::ir::SampleMethod::Bernoulli;
    // PG: SYSTEM assumes random block access (`NextSampleBlock != NULL`); BERNOULLI scans all pages sequentially.
    let spc_page_cost = if is_bernoulli { SEQ_PAGE_COST } else { RANDOM_PAGE_COST };
    let sample_pages = if is_bernoulli {
        rel_pages
    } else {
        crate::relstats::clamp_rows(rel_pages * samplefract)
    };
    let sample_tuples = crate::relstats::clamp_rows(rel_tuples * samplefract);
    let qual_per_tuple = match &rel {
        Some(r) => scan.quals.iter().map(|q| r.per_row(q)).sum::<f64>() * cost::CPU_OPERATOR_COST,
        None => scan.quals.len() as f64 * cost::CPU_OPERATOR_COST,
    } + scan_cost::subplan_eval_cost(&st.subplans, &scan.quals);
    let sel = match &rel {
        Some(r) => r.conjunction(&scan.quals),
        None => scan.quals.iter().fold(1.0, |acc, q| acc * cost::sel_of(q)),
    };
    let rows = crate::relstats::clamp_rows(sample_tuples * sel);
    let total = spc_page_cost * sample_pages + sample_tuples * (CPU_TUPLE_COST + qual_per_tuple);
    n.est = estimate(rows, total, n.est.width);
    Ok(n)
}

/// Scan of the rows `search` finds by their ctid.
fn tid_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    base: f64,
    search: TidSearch,
) -> Result<PlanNode> {
    let mut n = seq_scan_node(st, scan, table, out, vars, base)?;
    if let Some(rel) = RelEstimate::of(st, table.oid)? {
        let cost = scan_cost::tid_scan(&rel, &search, &scan.quals);
        n.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, ..n.est };
    }
    if let NodeKind::SeqScan(s) = &mut n.kind {
        s.filter = make_and(in_order(st, &scan.policies, tid::left(&search, &scan.quals)));
        s.tid = Some(Box::new(search));
    }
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
    direction: ScanDirection,
    ordering: Vec<SortKeySpec>,
    index_only: Option<IndexOnly>,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    base: f64,
) -> PlanNode {
    let ncols = out.len();
    let width = cost::output_width(&out);
    let index = index_ref(idx);
    let rows = index_rows(base, m.as_ref()).max(1.0);
    let (bounds, index_cond, tested, remaining) = match m {
        Some(m) => (m.bounds, m.conds.into_iter().map(fix_indexqual_operand).collect(), m.tested, m.remaining),
        None => (IndexBounds::default(), Vec::new(), Vec::new(), scan.quals.clone()),
    };
    let node = IndexScan {
        table: table.clone(),
        index,
        bounds,
        index_cond,
        tested,
        recheck_index_cond: false,
        filter: make_and(in_order(st, &scan.policies, remaining)),
        direction,
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; ncols],
        index_only,
        method: None,
    };
    let mut n = st.new_node(NodeKind::IndexScan(node), out);
    n.vars = vars;
    mark_unread(&mut n, scan.rt_index);
    n.ordering = ordering;
    n.est = estimate(rows, rows * (RANDOM_PAGE_COST + CPU_INDEX_TUPLE_COST), width);
    n
}

fn direct_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    d: Direct,
    ordering: Vec<SortKeySpec>,
    index_only: Option<IndexOnly>,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
) -> PlanNode {
    let width = cost::output_width(&out);
    // Rows that will be locked or changed keep the conditions of a partial predicate, since they are checked again
    // against newer row versions.
    let guaranteed = scan.quals.iter().filter(|q| scan.with_rowid && !d.left.contains(q) && implied(st.ctx.env, &d.predicate, q));
    let filter = d.left.iter().chain(guaranteed).cloned().collect();
    let node = IndexScan {
        table: table.clone(),
        index: index_ref(d.index),
        bounds: IndexBounds::default(),
        index_cond: d.conds,
        tested: Vec::new(),
        recheck_index_cond: false,
        filter: make_and(in_order(st, &scan.policies, filter)),
        direction: ScanDirection::Forward,
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; out.len()],
        index_only,
        method: Some(d.search),
    };
    let mut n = st.new_node(NodeKind::IndexScan(node), out);
    n.vars = vars;
    mark_unread(&mut n, scan.rt_index);
    n.ordering = ordering;
    n.est.width = width;
    n
}

/// Pick the access path for a base-table scan (module docs).
pub fn choose_scan(st: &mut PlannerState, scan: &LogicalScan, wanted: &Wanted) -> Result<PlanNode> {
    let plan = choose(st, scan, wanted)?;
    plan.ok_or_else(|| PgError::internal("a table has no access path"))
}

/// The first row in the order `keys`, if an index has it (PG `build_minmax_path`).
pub(crate) fn first_in_order(st: &mut PlannerState, scan: &LogicalScan, keys: Vec<SortKeySpec>) -> Result<Option<PlanNode>> {
    choose(st, scan, &Wanted { keys, first: true, ..Wanted::default() })
}

/// A btree index that can serve one scan.
#[derive(Clone)]
pub(crate) struct Candidate<'c> {
    pub idx: &'c Index,
    /// Conjuncts of the partial index predicate, which the quals imply.
    pub predicate: Vec<BoundExpr>,
    /// `None` when no condition matches a key.
    pub m: Option<IndexMatch>,
    dir: ScanDirection,
    /// The order in which the entries are read.
    pub(crate) ordering: Vec<SortKeySpec>,
    /// The order is the wanted one.
    ordered: bool,
    /// The index holds everything the scan reads.
    pub(crate) only: Option<IndexOnly>,
}

impl Candidate<'_> {
    /// The conditions a scan of the index still has to test. The partial predicate guarantees some.
    fn left<'q>(&'q self, env: &'q CatalogEnv, quals: &'q [BoundExpr]) -> impl Iterator<Item = &'q BoundExpr> {
        let left = self.m.as_ref().map_or(quals, |m| &m.remaining);
        left.iter().filter(|q| !implied(env, &self.predicate, q))
    }
}

/// The btree indexes worth a look for `scan`, newest first: PostgreSQL's order, which decides between
/// equally good ones.
pub(crate) fn candidates<'c>(
    st: &mut PlannerState<'c>,
    scan: &LogicalScan,
    table: &TableRef,
    wanted: &Wanted,
) -> Result<Vec<Candidate<'c>>> {
    let every = wanted.pick.is_some();
    let env: &'c CatalogEnv = st.ctx.env;
    let rt = scan.rt_index;
    let allowed = allowed(env, scan);
    let infos = collect_infos(env, &allowed, rt, false);
    let mut simplified = Vec::with_capacity(wanted.keys.len());
    for k in &wanted.keys {
        simplified.push(simplify_expr(st, k.expr.clone())?);
    }
    let mut indexes: Vec<&Index> = crate::system_index::indexes_of(env, table.oid);
    indexes.retain(|i| env.index_covers_snapshot(i));
    indexes.sort_by_key(|i| std::cmp::Reverse(i.oid));
    let mut out = Vec::new();
    for idx in indexes {
        if idx.key_columns().iter().any(|k| index_am::is_extension_btree(env, k.opclass)) {
            continue;
        }
        let Some(usable) = index_usable(st, idx, table.oid, rt, &scan.quals)? else { continue };
        // What the partial predicate guarantees is no index condition either, unless rows will be locked or changed
        // (PG `check_index_predicates`).
        let matched: Vec<BoundExpr> =
            allowed.iter().filter(|q| scan.with_rowid || usable.predicate.is_empty() || !implied(env, &usable.predicate, q)).cloned().collect();
        // The descriptions of the conditions say where each one stands among them.
        let own = (matched.len() < allowed.len()).then(|| collect_infos(env, &matched, rt, false));
        let mut m = build_match(env, idx, &usable, &matched, own.as_ref().unwrap_or(&infos), rt, false);
        if let Some(m) = &mut m {
            m.remaining.extend(scan.quals.iter().filter(|q| !allowed.contains(q)).cloned());
        }
        let fixed = m.as_ref().map_or(0, |m| m.bounds.eq.iter().take_while(|e| matches!(e, KeyEq::Value(_))).count());
        // A boolean column that a condition fixes is no member of a class with a constant, so it stays part of the order
        // when rows are wanted in its order (PG `indexcol_is_bool_constant_for_query`).
        let sorted_by = |key: &IndexKey| {
            key.column.is_some_and(|attnum| {
                usize::try_from(attnum - 1).is_ok_and(|i| col_type(table, i) == TypeId::BOOL)
                    && wanted.keys.iter().any(|w| matches!(&w.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == attnum))
            })
        };
        let fixed = idx.key_columns().iter().take(fixed).position(sorted_by).unwrap_or(fixed);
        let ordering =
            |dir| index_ordering(env, idx.key_columns(), &usable.exprs, fixed, rt, dir, table, &wanted.keys, &simplified);
        let only = index_only(st, scan, idx, &usable.predicate);
        let forward = ordering(ScanDirection::Forward);
        let mut found = Vec::with_capacity(2);
        let ordered = wanted.given_by(&forward);
        if every || ordered || m.is_some() || only.is_some() || !usable.predicate.is_empty() {
            found.push((ScanDirection::Forward, forward, ordered));
        }
        let backward = ordering(ScanDirection::Backward);
        if every || wanted.given_by(&backward) {
            found.push((ScanDirection::Backward, backward, true));
        }
        for (dir, ordering, ordered) in found {
            out.push(Candidate { idx, predicate: usable.predicate.clone(), m: m.clone(), dir, ordering, ordered, only: only.clone() });
        }
    }
    Ok(out)
}

/// The scans of indexes of other methods than btree that return their rows one at a time.
fn direct_scans<'c>(st: &mut PlannerState<'c>, scan: &LogicalScan, table: &TableRef, wanted: &Wanted) -> Result<Vec<Direct<'c>>> {
    let allowed = allowed(st.ctx.env, scan);
    let mut keys = Vec::with_capacity(wanted.keys.len());
    for k in &wanted.keys {
        keys.push(SortKeySpec { expr: simplify_expr(st, k.expr.clone())?, ..k.clone() });
    }
    let covers = |st: &PlannerState, idx: &Index, predicate: &[BoundExpr]| index_only(st, scan, idx, predicate).is_some();
    bitmap::direct_scans(st, table, scan.rt_index, &allowed, &scan.quals, &keys, &covers)
}

/// Adjust cost for pgvector HNSW/IVFFlat KNN scans. Returns `false` if a vector index is offered
/// without an ordering operator (vector indexes only answer `ORDER BY <op> $1`).
fn adjust_vector_cost(env: &CatalogEnv, rel: &RelEstimate, d: &Direct, cost: &mut Cost) -> bool {
    let Some(am) = pgarbor_catalog::index_am::vector_am_of(env, d.index.user_am) else {
        return true;
    };
    if d.search.order_by.is_empty() {
        return false;
    }
    let log_n = rel.tuples.max(2.0).log2();
    let startup = match am {
        pgarbor_catalog::index_am::VectorAm::Hnsw => (log_n * 0.5).max(0.01),
        pgarbor_catalog::index_am::VectorAm::Ivfflat => (rel.tuples.max(1.0).sqrt() * 0.25).max(0.01),
    };
    cost.startup = cost.startup.min(startup);
    cost.total = (cost.startup + rel.tuples.max(1.0) * 0.001).min(cost.total);
    true
}

/// Cost of `d`, a scan of an index of another method than btree (`only`: it reads nothing else).
fn direct_cost(rel: &RelEstimate, d: &Direct, only: bool) -> Cost {
    let search = scan_cost::method_search(rel, d.index, &d.predicate, &d.conds, d.search.order_by.len());
    scan_cost::index_scan(rel, &search, &d.left, only)
}

/// Table columns the entries of `idx` hold (`amcanreturn`), in index order. A column that is also a key whose entries
/// do not lead back to the value is not among them.
fn returned_columns(env: &CatalogEnv, idx: &Index) -> Vec<i16> {
    if idx.key_columns().iter().all(|k| index_am::key_rule(env, k.opclass) == Some(KeyRule::Ordered)) {
        return idx.referenced_columns();
    }
    // Entries ordered by a function of the user are not laid out like the others.
    if idx.method == IndexMethod::Btree {
        return Vec::new();
    }
    let keys = idx.key_columns().len();
    let returned = |i: usize, k: &IndexKey| {
        let opclass = (i < keys).then_some(k.opclass);
        index_am::returnable(env, idx.method, i + 1, opclass).unwrap_or(opclass.is_none())
    };
    let columns = |wanted: bool| {
        let of = idx.keys.iter().enumerate().filter(move |(i, k)| returned(*i, k) == wanted);
        of.filter_map(|(_, k)| k.column).collect::<Vec<i16>>()
    };
    let lost = columns(false);
    let mut out: Vec<i16> = Vec::new();
    for c in columns(true) {
        if !lost.contains(&c) && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// What an index-only scan of `idx` would read, when that is all `scan` needs (PG `check_index_only`).
/// A column needed only for a condition that the partial `predicate` guarantees does not count.
pub(crate) fn index_only(st: &PlannerState, scan: &LogicalScan, idx: &Index, predicate: &[BoundExpr]) -> Option<IndexOnly> {
    if !st.ctx.options.enable_indexonlyscan || scan.with_rowid || !scan.system.is_empty() {
        return None;
    }
    let reads = scan.reads.as_ref()?;
    let columns = returned_columns(st.ctx.env, idx);
    if columns.is_empty() {
        return None;
    }
    let tested_here = !predicate.is_empty() && reads.tested_by.iter().all(|q| scan.quals.contains(q));
    let mut tested: Vec<ColumnRef> = Vec::new();
    for q in scan.quals.iter().filter(|q| !implied(st.ctx.env, predicate, q)) {
        q.collect_columns(0, &mut tested);
    }
    let read = reads.columns.iter().filter(|a| !(tested_here && reads.only_tested.contains(a)));
    let tested = tested.iter().filter(|c| c.rt_index == scan.rt_index).map(|c| &c.attnum);
    let covered = read.chain(tested).all(|a| columns.contains(a));
    // A key that is an expression comes back only from a btree.
    let all_returnable = idx.method == IndexMethod::Btree
        || idx.keys.iter().all(|k| k.column.is_some_and(|c| columns.contains(&c)));
    covered.then_some(IndexOnly { columns, all_returnable, listed: None })
}

/// Attribute number of the variable that stands for column `attnum` where an index-only scan leaves it
/// NULL. No expression names it, so a use of the column that the planner did not foresee is an error.
pub(crate) fn unread_attnum(attnum: i16) -> i16 {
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
enum Way<'c> {
    Seq,
    /// Position of the index among the candidates.
    Index(usize),
    /// Position among the scans of indexes of other methods than btree.
    Direct(usize),
    Bitmap(Path<'c>),
    Tid(TidSearch),
}

/// Order bitmap candidates with parameterized join paths before unparameterized restriction paths,
/// matching PG 18.7 `indxpath.c:406` (`this_path_set = list_concat(join_paths, bitindexpaths)`),
/// so `BitmapAnd` preserves join-index-first order when cost and selectivity tie.
fn bitmap_candidates<'c>(all: &[Candidate<'c>], has_wanted_keys: bool) -> Vec<Candidate<'c>> {
    let is_param = |c: &Candidate<'_>| {
        c.m.as_ref().is_some_and(|m| {
            m.conds.iter().any(|q| {
                q.any(&mut |e| matches!(&e.kind, ExprKind::Column(col) if col.levels_up == crate::join::MARK_LEVEL))
            })
        })
    };
    let mut out: Vec<Candidate<'c>> = all.iter().filter(|c| is_param(c)).cloned().collect();
    out.extend(all.iter().filter(|c| !is_param(c)).cloned());
    // `bitmap_paths::Path::of_index` skips whole-index bitmaps when `ordering` is non-empty.
    // Bitmap scans produce no order, so clear irrelevant index ordering when ordering was requested
    // and this candidate does not satisfy it (e.g. `matest2_pkey` in PG 18.7 `inherit.sql`
    // `min(1 - id)`), or when there are no scan quals (e.g. `rescan_bhs` in `join.sql:11483`),
    // while keeping ordering when filtered fallback passes may carry an unpassed plain-column
    // `ORDER BY` (e.g. `pg_proc` in `btree_index.sql:529`).
    for c in &mut out {
        if has_wanted_keys && !c.ordered {
            c.ordering.clear();
        }
    }
    out
}

/// Whether `expr` is an `OR` qual whose every arm is represented in `uses` (including arms merged into
/// a grouped sub-`OR` by `bitmap_paths::grouped_arms`), collecting the matched entries of `uses`.
fn or_covered(expr: &BoundExpr, uses: &[BoundExpr], quals: &[BoundExpr]) -> Option<Vec<BoundExpr>> {
    let ExprKind::Bool(b) = &expr.kind else { return None };
    if b.op != BoolOp::Or || b.args.is_empty() {
        return None;
    }
    let mut matched = Vec::new();
    for arm in &b.args {
        if let Some(u) = uses.iter().find(|u| *u == arm) {
            matched.push(u.clone());
            continue;
        }
        if let Some(sub) = or_covered(arm, uses, quals) {
            matched.extend(sub);
            continue;
        }
        let mut found = false;
        for u in uses {
            if let ExprKind::Bool(ub) = &u.kind
                && ub.op == BoolOp::Or
                && ub.args.contains(arm)
            {
                matched.push(u.clone());
                found = true;
                break;
            }
        }
        if found {
            continue;
        }
        let conjuncts = split_conjuncts(arm.clone());
        let conj_hits: Vec<BoundExpr> = conjuncts.into_iter().filter(|c| uses.contains(c)).collect();
        if conj_hits.is_empty() {
            return None;
        }
        matched.extend(conj_hits);
    }
    // Require at least one matched item not already standing as a top-level qual so unrelated
    // top-level equalities cannot masquerade as a BitmapOr covering a separate OR clause.
    matched.iter().any(|u| !quals.contains(u)).then_some(matched)
}

/// Map `Path::uses()` arm conditions back to any top-level `OR` quals in `quals` that they satisfy,
/// so `optimizer::indxpath::get_join_index_paths` recognizes parameterized `BitmapOr` join paths.
fn bitmap_by(quals: &[BoundExpr], uses: Vec<BoundExpr>) -> Vec<BoundExpr> {
    let mut out = uses.clone();
    let mut replaced = Vec::new();
    for q in quals {
        if out.contains(q) {
            continue;
        }
        if let Some(hits) = or_covered(q, &uses, quals) {
            replaced.extend(hits);
            out.push(q.clone());
        }
    }
    if !replaced.is_empty() {
        out.retain(|u| quals.contains(u) || !replaced.contains(u));
    }
    out
}

/// The cheapest way to read the table for what is `wanted` of its rows, `None` if there is none.
#[allow(clippy::too_many_arguments)]
fn best_way<'c>(
    env: &CatalogEnv,
    options: &PlanOptions,
    subplans: &[crate::plan::SubPlanDef],
    scan: &LogicalScan,
    wanted: &Wanted,
    rel: &RelEstimate,
    all: &[Candidate],
    direct: &[(Direct, Option<IndexOnly>)],
    bitmap: Option<Path<'c>>,
    tids: Vec<TidSearch>,
) -> Option<Way<'c>> {
    let quals = &scan.quals;
    let rows = rel.rows(quals);
    let mut best: Option<(u32, Cost, Way<'c>)> = None;
    let mut offer = |on: bool, cost: Cost, ordered: bool, way: Way<'c>| {
        let disabled = u32::from(!on);
        let wins = |(old_disabled, old, _): &(u32, Cost, Way<'c>)| {
            if wanted.first {
                // Only the part up to the first row counts.
                disabled.cmp(old_disabled).then(cost.part(1.0 / rows).total_cmp(&old.part(1.0 / rows))).is_lt()
            } else if let Some(frac) = wanted.fraction {
                let share = (frac / rows).clamp(0.0, 1.0);
                disabled.cmp(old_disabled).then(cost.part(share).total_cmp(&old.part(share))).is_lt()
            } else {
                paths::replaces((disabled, cost), (*old_disabled, *old))
            }
        };
        if (ordered || !wanted.first) && best.as_ref().is_none_or(wins) {
            best = Some((disabled, cost, way));
        }
    };
    let all_sub = scan_cost::subplan_eval_cost(subplans, quals);
    for tid in tids {
        let mut cost = scan_cost::tid_scan(rel, &tid, quals);
        let tid_rows = if tid.is_range() { rel.tuples * rel.conjunction(&tid.conds) } else { tid.tests.len() as f64 };
        cost.total += tid_rows * all_sub;
        offer(options.enable_tidscan, cost, false, Way::Tid(tid));
    }
    let mut cost = scan_cost::sequential(rel, quals);
    cost.total += rel.tuples * all_sub;
    offer(options.enable_seqscan, cost, false, Way::Seq);
    for (i, c) in all.iter().enumerate() {
        let search = scan_cost::btree_search(rel, c.idx, &c.predicate, c.m.as_ref());
        let mut cost = scan_cost::index_scan(rel, &search, c.left(env, quals), c.only.is_some());
        cost.total += search.rows * scan_cost::subplan_eval_cost(subplans, c.left(env, quals));
        offer(options.enable_indexscan, cost, c.ordered, Way::Index(i));
    }
    for (i, (d, only)) in direct.iter().enumerate() {
        let search = scan_cost::method_search(rel, d.index, &d.predicate, &d.conds, d.search.order_by.len());
        let mut cost = scan_cost::index_scan(rel, &search, &d.left, only.is_some());
        cost.total += search.rows * scan_cost::subplan_eval_cost(subplans, &d.left);
        if adjust_vector_cost(env, rel, d, &mut cost) {
            offer(options.enable_indexscan, cost, !d.search.order_by.is_empty(), Way::Direct(i));
        }
    }
    if let Some(path) = bitmap {
        let mut cost = path.heap_cost(rel, quals);
        cost.total += crate::relstats::clamp_rows(rel.tuples * path.selectivity()) * all_sub;
        offer(options.enable_bitmapscan, cost, false, Way::Bitmap(path));
    }
    best.map(|(_, _, way)| way)
}

/// The conditions of `scan` that may be evaluated before its row security conditions.
pub(crate) fn allowed(env: &CatalogEnv, scan: &LogicalScan) -> Vec<BoundExpr> {
    scan.quals.iter().filter(|q| may_go_first(env, &scan.policies, q)).cloned().collect()
}

/// A way to read a table, by name.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Pick {
    Seq,
    Index(Oid, ScanDirection),
    Bitmap,
    /// Position among the searches by row id.
    Tid(usize),
    /// Position among the scans of indexes of other methods ([`direct_scans`]).
    Direct(usize),
}

/// What a way to read a table costs, and the order it gives.
#[derive(Clone, Debug)]
pub(crate) struct Choice {
    pub pick: Pick,
    pub disabled: u32,
    pub cost: Cost,
    pub order: Vec<SortKeySpec>,
    /// The conditions it searches by.
    pub by: Vec<BoundExpr>,
    /// It reads less than the table: there are conditions, a partial index, or everything is in the index.
    pub narrows: bool,
    /// Set if workers can share it.
    pub shared: Option<scan_cost::Shared>,
}

/// Every way to read the table of `scan`; a scan with one of them as `Wanted::pick` takes it. `names` are sort keys that an index may have as expressions. With `loops`, the
/// scan is repeated that often, with other values in its conditions.
pub(crate) fn choices(st: &mut PlannerState, scan: &LogicalScan, table: &TableRef, names: &[SortKeySpec], loops: Option<f64>) -> Result<Vec<Choice>> {
    let rel = RelEstimate::of(st, table.oid)?;
    choices_of(st, scan, table, names, loops, rel)
}

/// The ways to read a system catalog that is alone in its query. In a join it is read in one way.
pub(crate) fn catalog_choices(st: &mut PlannerState, scan: &LogicalScan, table: &TableRef, names: &[SortKeySpec], loops: Option<f64>) -> Result<Vec<Choice>> {
    let rel = crate::system_index::estimate(st, table.oid);
    choices_of(st, scan, table, names, loops, rel)
}

fn choices_of<'c>(
    st: &mut PlannerState<'c>,
    scan: &LogicalScan,
    table: &TableRef,
    names: &[SortKeySpec],
    loops: Option<f64>,
    mut rel: Option<RelEstimate<'c>>,
) -> Result<Vec<Choice>> {
    let wanted = Wanted { keys: names.to_vec(), loops, pick: Some(Pick::Seq), ..Wanted::default() };
    let quals = &scan.quals;
    if let (Some(rel), Some(loops)) = (&mut rel, loops) {
        rel.loops = loops.max(1.0);
    }
    let zero = Cost::default();
    let mut out = Vec::new();
    let plain = |pick, on: bool, cost| Choice { pick, disabled: u32::from(!on), cost, order: Vec::new(), by: Vec::new(), narrows: false, shared: None };
    let (seq, by_index, by_bitmap, by_tid) = {
        let o = &st.ctx.options;
        (o.enable_seqscan, o.enable_indexscan, o.enable_bitmapscan, o.enable_tidscan)
    };
    let all_sub = scan_cost::subplan_eval_cost(&st.subplans, quals);
    for (i, tid) in tids(st, scan, loops.is_some()).iter().enumerate() {
        let cost = rel.as_ref().map_or(zero, |r| {
            let mut c = scan_cost::tid_scan(r, tid, quals);
            let tid_rows = if tid.is_range() { r.tuples * r.conjunction(&tid.conds) } else { tid.tests.len() as f64 };
            c.total += tid_rows * all_sub;
            c
        });
        out.push(Choice { by: tid.conds.clone(), narrows: true, ..plain(Pick::Tid(i), by_tid, cost) });
    }
    if out.iter().any(|c| c.by.iter().any(|q| q.any(&mut |e| matches!(e.kind, ExprKind::CurrentOf(_))))) {
        return Ok(out);
    }
    let shared = rel.as_ref().map(|r| scan_cost::shared_sequential(r, quals));
    let seq_cost = rel.as_ref().map_or(zero, |r| {
        let mut c = scan_cost::sequential(r, quals);
        c.total += r.tuples * all_sub;
        c
    });
    out.push(Choice { shared, ..plain(Pick::Seq, seq, seq_cost) });
    let Some(rel) = rel else { return Ok(out) };
    let all = candidates(st, scan, table, &wanted)?;
    for c in &all {
        let search = scan_cost::btree_search(&rel, c.idx, &c.predicate, c.m.as_ref());
        let mut cost = scan_cost::index_scan(&rel, &search, c.left(st.ctx.env, quals), c.only.is_some());
        cost.total += search.rows * scan_cost::subplan_eval_cost(&st.subplans, c.left(st.ctx.env, quals));
        let by = c.m.iter().flat_map(|m| m.matched.iter().map(|q| q.qual.clone())).collect();
        let narrows = c.m.is_some() || c.only.is_some() || !c.predicate.is_empty();
        let shared = loops.is_none().then(|| scan_cost::shared_index_scan(&rel, &search, c.left(st.ctx.env, quals), c.only.is_some()));
        out.push(Choice { order: c.ordering.clone(), by, narrows, shared, ..plain(Pick::Index(c.idx.oid, c.dir), by_index, cost) });
    }
    // Hash, GiST and SP-GiST indexes, read one row at a time.
    for (i, d) in direct_scans(st, scan, table, &wanted)?.iter().enumerate() {
        let only = index_only(st, scan, d.index, &d.predicate).is_some();
        let by = scan.quals.iter().filter(|q| !d.left.contains(q)).cloned().collect();
        let order = if d.search.order_by.is_empty() { Vec::new() } else { names.to_vec() };
        let search = scan_cost::method_search(&rel, d.index, &d.predicate, &d.conds, d.search.order_by.len());
        let mut cost = scan_cost::index_scan(&rel, &search, &d.left, only);
        cost.total += search.rows * scan_cost::subplan_eval_cost(&st.subplans, &d.left);
        if !adjust_vector_cost(st.ctx.env, &rel, d, &mut cost) {
            continue;
        }
        out.push(Choice { order, by, narrows: true, ..plain(Pick::Direct(i), by_index, cost) });
    }
    let columns: Vec<BoundExpr> = (0..table.ncols as usize).map(|i| BoundExpr::column(0, scan.rt_index, (i + 1) as i16, col_type(table, i))).collect();
    let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || quals.is_empty());
    if let Some(path) = bitmap_paths::best(st, scan, table, &columns, &rel, &b_all)? {
        let mut cost = path.heap_cost(&rel, quals);
        cost.total += crate::relstats::clamp_rows(rel.tuples * path.selectivity()) * all_sub;
        let shared = loops.is_none().then(|| scan_cost::shared_bitmap(&rel, path.selectivity(), quals));
        let by = bitmap_by(quals, path.uses());
        out.push(Choice { by, narrows: true, shared, ..plain(Pick::Bitmap, by_bitmap, cost) });
    }
    Ok(out)
}

fn tids(st: &PlannerState, scan: &LogicalScan, repeated: bool) -> Vec<TidSearch> {
    // PG takes `CURRENT OF` as a TID condition whatever row security says.
    let current_of = |q: &&BoundExpr| matches!(q.kind, ExprKind::CurrentOf(_)) || may_go_first(st.ctx.env, &scan.policies, q);
    let usable: Vec<BoundExpr> = scan.quals.iter().filter(current_of).cloned().collect();
    let mut tids = tid::searches(&usable, scan.rt_index);
    if repeated {
        // PostgreSQL takes nothing but `ctid = value` from another table.
        tids.retain(|t| matches!(t.tests[..], [TidTest::Equal(_)]));
    }
    tids
}

fn choose(st: &mut PlannerState, scan: &LogicalScan, wanted: &Wanted) -> Result<Option<PlanNode>> {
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
    } else if is_virtual && table.oid < pgarbor_common::FIRST_NORMAL_OID {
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

    // Nothing but an index will do.
    let only_index = wanted.first;
    if only_index && (is_virtual || matches!(scan.source, ScanSource::Sample { .. })) {
        return Ok(None);
    }
    if let ScanSource::Sample { sample, .. } = &scan.source {
        return sample_scan_node(st, scan, table, sample, out, vars, base).map(Some);
    }
    if let Some(n) = crate::foreign::scan_node(st, scan, table, &out, &vars, base) {
        return Ok(Some(n));
    }

    if is_virtual {
        if let Some(n) = catalog_index_scan(st, scan, table, &out, &vars, wanted)? {
            return Ok(Some(n));
        }
        let width = cost::output_width(&out);
        let node = VirtualScan {
            table: table.clone(),
            system: scan.system.clone(),
            eq_filters: virtual_eq_filters(st.ctx.env, quals, rt),
            filter: crate::qual_order::filter(st, quals.clone()),
        };
        let mut n = st.new_node(NodeKind::VirtualScan(node), out);
        n.vars = vars;
        // Virtual relations retain their fixed cardinality. Applying table
        // selectivity here also changes which side of catalog joins builds.
        n.est = estimate(base, base * CPU_TUPLE_COST, width);
        return Ok(Some(n));
    }

    let mut tids = tids(st, scan, false);
    if tids.iter().any(|t| t.tests.contains(&TidTest::Current)) {
        return tid_scan_node(st, scan, table, out, vars, base, tids.remove(0)).map(Some);
    }
    if wanted.loops.is_some() {
        // PostgreSQL takes nothing but `ctid = value` from another table.
        tids.retain(|t| matches!(t.tests[..], [TidTest::Equal(_)]));
    }
    let mut all = candidates(st, scan, table, wanted)?;
    let direct = direct_scans(st, scan, table, wanted)?;
    let mut direct: Vec<(Direct, Option<IndexOnly>)> =
        direct.into_iter().map(|d| (index_only(st, scan, d.index, &d.predicate), d)).map(|(only, d)| (d, only)).collect();
    let options = &st.ctx.options;
    let mut rel = RelEstimate::of(st, table.oid)?;
    if let (Some(rel), Some(loops)) = (&mut rel, wanted.loops) {
        rel.loops = loops.max(1.0);
    }
    let way = match &rel {
        Some(rel) => {
            let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || quals.is_empty());
            let mut bitmap = || bitmap_paths::best(st, scan, table, &vars, rel, &b_all);
            match &wanted.pick {
                None => {
                    let bitmap = bitmap()?;
                    best_way(st.ctx.env, options, &st.subplans, scan, wanted, rel, &all, &direct, bitmap, tids)
                }
                Some(Pick::Seq) => Some(Way::Seq),
                Some(Pick::Index(oid, dir)) => all.iter().position(|c| c.idx.oid == *oid && c.dir == *dir).map(Way::Index),
                Some(Pick::Bitmap) => bitmap()?.map(Way::Bitmap),
                Some(Pick::Tid(i)) if *i < tids.len() => Some(Way::Tid(tids.swap_remove(*i))),
                Some(Pick::Tid(_)) => None,
                Some(Pick::Direct(i)) => Some(Way::Direct(*i)),
            }
        }
        None => Some(Way::Seq),
    };
    let i = match (way, &rel) {
        (Some(Way::Index(i)), _) if i < all.len() => i,
        (Some(Way::Direct(i)), Some(rel)) if i < direct.len() => {
            let (d, only) = direct.swap_remove(i);
            let cost = direct_cost(rel, &d, only.is_some());
            let rows = cost::estimate_scan_rows(st, scan)?;
            let ordering = if d.search.order_by.is_empty() { Vec::new() } else { wanted.keys.clone() };
            let mut n = direct_scan_node(st, scan, table, d, ordering, only, out, vars);
            n.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: n.est.width };
            return Ok(Some(n));
        }
        (Some(Way::Tid(search)), _) => return tid_scan_node(st, scan, table, out, vars, base, search).map(Some),
        (Some(Way::Bitmap(path)), Some(rel)) => return Ok(Some(path.heap_scan(st, scan, table, out, vars, rel))),
        _ if only_index => return Ok(None),
        _ => return seq_scan_node(st, scan, table, out, vars, base).map(Some),
    };
    let c = all.swap_remove(i);
    let search = rel.as_ref().map(|r| scan_cost::btree_search(r, c.idx, &c.predicate, c.m.as_ref()));
    let cost = rel.as_ref().zip(search.as_ref()).map(|(rel, search)| scan_cost::index_scan(rel, search, c.left(st.ctx.env, quals), c.only.is_some()));
    // A condition the partial predicate already guarantees needs no filter. Rows that will be locked or
    // changed keep it, since it is rechecked against newer row versions.
    let Candidate { idx, predicate, mut m, dir, ordering, only, .. } = c;
    let rows = cost::estimate_scan_rows(st, scan)?;
    let mut scan = scan.clone();
    if !scan.with_rowid && !predicate.is_empty() {
        match &mut m {
            Some(m) => m.remaining.retain(|q| !implied(st.ctx.env, &predicate, q)),
            None => scan.quals.retain(|q| !implied(st.ctx.env, &predicate, q)),
        }
    }
    let mut n = index_scan_node(st, &scan, table, idx, m, dir, ordering, only, out, vars, base);
    if let Some(c) = cost {
        n.est = Estimate { startup_cost: c.startup, total_cost: c.total, rows, width: n.est.width };
    }
    Ok(Some(n))
}

/// The index or bitmap scan of a system catalog, where one with a condition or in the wanted order is
/// cheapest.
fn catalog_index_scan(
    st: &mut PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    out: &[OutCol],
    vars: &[BoundExpr],
    wanted: &Wanted,
) -> Result<Option<PlanNode>> {
    // Row ids and system columns are numbered over the whole catalog.
    if !crate::system_index::scans_by_index(scan, table) {
        return Ok(None);
    }
    let Some(mut rel) = crate::system_index::estimate(st, table.oid) else { return Ok(None) };
    if let Some(loops) = wanted.loops {
        rel.loops = loops.max(1.0);
    }
    let mut all = candidates(st, scan, table, wanted)?;
    let i = match &wanted.pick {
        // The search over paths has chosen.
        Some(Pick::Bitmap) => {
            let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || scan.quals.is_empty());
            let bitmap = bitmap_paths::best(st, scan, table, vars, &rel, &b_all)?;
            return Ok(bitmap.map(|path| path.heap_scan(st, scan, table, out.to_vec(), vars.to_vec(), &rel)));
        }
        Some(Pick::Index(oid, dir)) => all.iter().position(|c| c.idx.oid == *oid && c.dir == *dir).unwrap_or(all.len()),
        Some(_) => return Ok(None),
        None => {
            all.retain(|c| c.ordered && !wanted.keys.is_empty() || c.m.as_ref().is_some_and(IndexMatch::narrows));
            let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || scan.quals.is_empty());
            let bitmap = bitmap_paths::best(st, scan, table, vars, &rel, &b_all)?;
            if all.is_empty() && bitmap.is_none() {
                return Ok(None);
            }
            match best_way(st.ctx.env, &st.ctx.options, &st.subplans, scan, wanted, &rel, &all, &[], bitmap, Vec::new()) {
                Some(Way::Index(i)) => i,
                Some(Way::Bitmap(path)) => return Ok(Some(path.heap_scan(st, scan, table, out.to_vec(), vars.to_vec(), &rel))),
                _ => return Ok(None),
            }
        }
    };
    if i >= all.len() {
        return Ok(None);
    }
    let c = all.swap_remove(i);
    let search = scan_cost::btree_search(&rel, c.idx, &c.predicate, c.m.as_ref());
    let cost = scan_cost::index_scan(&rel, &search, c.left(st.ctx.env, &scan.quals), c.only.is_some());
    let rows = rel.rows(&scan.quals);
    let Candidate { idx, m, dir, ordering, only, .. } = c;
    let mut n = index_scan_node(st, scan, table, idx, m, dir, ordering, only, out.to_vec(), vars.to_vec(), rows);
    n.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: n.est.width };
    Ok(Some(n))
}

/// A conjunct that an index answers.
#[derive(Clone, Debug, PartialEq)]
pub struct MatchedQual {
    pub qual: BoundExpr,
    /// The index conditions say all that it does. Otherwise it is also in the filter.
    pub exact: bool,
}

/// Result of matching quals against one index (exposed for the join planner's parameterized
/// inner-index lookups).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexMatch {
    pub index_oid: pgarbor_common::Oid,
    /// The range of the index that is read.
    pub bounds: IndexBounds,
    /// The index conditions, key on the left, by key column (`Index Cond`).
    pub conds: Vec<BoundExpr>,
    /// Key column (0-based) of each of `conds`.
    pub columns: Vec<usize>,
    /// Positions in `conds` of those that `bounds` does not enforce.
    pub tested: Vec<usize>,
    /// The conjuncts behind `conds` as the query has them (`Recheck Cond`).
    pub matched: Vec<MatchedQual>,
    /// Conjuncts left for the filter.
    pub remaining: Vec<BoundExpr>,
    /// Whole unique index covered by equalities (<= 1 row).
    pub unique_point: bool,
    /// Number of equality-covered key columns.
    pub eq_cols: usize,
}

impl IndexMatch {
    /// The conditions bound the range that is read, by more than leaving out NULLs.
    pub fn narrows(&self) -> bool {
        self.eq_cols > 0 || self.bounds.lower.is_some() || self.bounds.upper.is_some()
    }

    /// The whole of `idx`, with every condition left to test.
    pub(crate) fn whole(idx: &Index, quals: &[BoundExpr]) -> IndexMatch {
        IndexMatch {
            index_oid: idx.oid,
            bounds: IndexBounds::default(),
            conds: Vec::new(),
            columns: Vec::new(),
            tested: Vec::new(),
            matched: Vec::new(),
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
                    opclass_options: Vec::new(),
                    collation: None,
                    expr_collation: 0,
                    descending: false,
                    sort_written: false,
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
                tablespace: None,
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

    /// The query level that is nothing but `scan`.
    fn plan_of(scan: LogicalScan) -> crate::logical::LogicalPlan {
        let types: Vec<TypeId> = match &scan.source {
            ScanSource::Table { table, .. } => table.col_types.clone(),
            _ => Vec::new(),
        };
        let vars: Vec<BoundExpr> = types.iter().zip(1i16..).map(|(ty, attnum)| col(attnum, *ty)).collect();
        let out = types.iter().map(|ty| OutCol { name: String::new(), ty: *ty }).collect();
        crate::logical::LogicalPlan { rels: vec![scan.rt_index], node: crate::logical::LogicalNode::Scan(Box::new(scan)), vars, out, level: 0 }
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
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        }
    }

    fn ctx_for(env: &CatalogEnv, options: PlanOptions) -> PlanContext<'_> {
        PlanContext { env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() }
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
        let node = choose_scan(&mut st, &scan, &Wanted::default())?;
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
        let node = choose_scan(&mut st, &scan, &Wanted::default())?;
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
        let node = choose_scan(&mut st, &scan, &Wanted::default())?;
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
                unknown_eq_false: false,
            };
            BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), TypeId::INT4)
        };
        assert!(value_ok(&sub(Vec::new()), 1, false));
        assert!(!value_ok(&sub(vec![int4(1)]), 1, false));
        assert!(!value_ok(&sub(vec![col(1, TypeId::INT4)]), 1, false));
        let outer_col = BoundExpr::column(crate::join::MARK_LEVEL, 2, 1, TypeId::INT4);
        assert!(value_ok(&sub(vec![outer_col.clone()]), 1, false));
        // Outer-parameterized EXISTS subplan (partition_prune:2076).
        let exists = BoundExpr::new(
            ExprKind::SubPlan(Box::new(pgarbor_sql::ir::SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Exists,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: vec![outer_col],
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        assert!(value_ok(&exists, 1, false));
    }

    #[test]
    fn bitmap_by_maps_or_arms_back_to_parent_or_qual() {
        let a = op("=", col(2, TypeId::INT4), int4(1));
        let b = op("=", col(3, TypeId::INT4), int4(2));
        let or_q = BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Or, args: vec![a.clone(), b.clone()] })), TypeId::BOOL);
        let c = op("=", col(1, TypeId::INT4), int4(3));
        assert_eq!(bitmap_by(&[or_q.clone(), c.clone()], vec![a.clone(), b.clone()]), vec![or_q.clone()]);
        assert_eq!(bitmap_by(&[or_q.clone(), c.clone()], vec![a.clone(), b.clone(), c.clone()]), vec![c.clone(), or_q.clone()]);
        // Unrelated top-level quals do not claim an OR qual.
        assert_eq!(bitmap_by(&[a.clone(), b.clone(), or_q], vec![a.clone(), b.clone()]), vec![a, b]);
    }

    #[test]
    fn a_condition_behind_the_first_key_column_is_tested_on_the_entries() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, ..PlanOptions::default() });
        let mut st = PlannerState::new(&ctx);
        let second = op("=", col(3, TypeId::INT4), int4(2));
        let node = choose_scan(&mut st, &table_scan(tbl, vec![second.clone()]), &Wanted::default())?;
        let NodeKind::BitmapHeapScan(heap) = &node.kind else { return Err(PgError::internal("expected a bitmap scan")) };
        let NodeKind::BitmapIndexScan(search) = &heap.source.kind else { return Err(PgError::internal("expected an index")) };
        assert_eq!((search.index.name.as_str(), &search.bounds), ("t_a_b", &Some(IndexBounds::default())));
        assert_eq!((&search.index_cond, &search.tested, &heap.filter), (&vec![second.clone()], &vec![0], &None));

        let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
        let mut st = PlannerState::new(&ctx);
        let first = op(">", col(2, TypeId::INT4), int4(1));
        let node = choose_scan(&mut st, &table_scan(tbl, vec![second.clone(), first.clone()]), &Wanted::default())?;
        let s = index_scan_of(&node)?;
        assert_eq!(s.bounds.lower, Some(RangeEnd { value: int4(1), inclusive: false }));
        assert_eq!((&s.index_cond, &s.tested, &s.filter), (&vec![first, second], &vec![1], &None));
        Ok(())
    }

    #[test]
    fn int8_constant_on_int4_key_is_cast_to_key_type() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
        let mut st = PlannerState::new(&ctx);
        let int8 = BoundExpr::constant(Datum::Int8(5), TypeId::INT8);
        let scan = table_scan(tbl, vec![op("=", col(2, TypeId::INT4), int8)]);
        let node = choose_scan(&mut st, &scan, &Wanted::default())?;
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
        let goal = paths::Goal { order: wanted.clone(), ..paths::Goal::part(10.0) };
        let rel = crate::upper::paths(&mut st, &plan_of(scan), goal)?;
        let Some(first) = rel.sorted(&wanted, true).cloned() else {
            return Err(PgError::internal("expected a scan in this order"));
        };
        let node = first.build(&mut st)?;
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
        let node = choose_scan(&mut st, &table_scan(tbl, quals.clone()), &Wanted::default())?;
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
        assert!(matches!(choose_scan(&mut st, &by_key, &Wanted::default())?.kind, NodeKind::IndexScan(_)));
        Ok(())
    }

    #[test]
    fn index_scans_disabled_uses_seq_scan() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let options = PlanOptions { enable_indexscan: false, enable_bitmapscan: false, ..PlanOptions::default() };
        let ctx = ctx_for(&env, options);
        let mut st = PlannerState::new(&ctx);
        let scan = table_scan(tbl, vec![op("=", col(1, TypeId::INT4), int4(5))]);
        let node = choose_scan(&mut st, &scan, &Wanted::default())?;
        assert!(matches!(node.kind, NodeKind::SeqScan(_)));
        Ok(())
    }

    #[test]
    fn sample_scan_costs_system_and_bernoulli() -> Result<()> {
        use pgarbor_catalog::model::stats::RelationStats;
        use pgarbor_sql::ir::{SampleMethod, TableSample};

        let (mut kv, env, tbl) = fixture()?;
        let mut stats = RelationStats::new(tbl);
        stats.pages = 10;
        stats.tuples = 100.0;
        let (_r, env) = testing::run(&mut kv, &env, |t| t.update_stats(tbl, |s| *s = stats))?;
        let ctx = ctx_for(&env, PlanOptions::default());
        let mut st = PlannerState::new(&ctx);
        let base_scan = table_scan(tbl, Vec::new());
        let ScanSource::Table { table, .. } = base_scan.source.clone() else {
            return Err(PgError::internal("expected table scan"));
        };
        let mk_sample = |method: SampleMethod, pct: f32| {
            let sample = TableSample {
                method,
                percent: BoundExpr::constant(Datum::Float4(pct), TypeId::FLOAT4),
                repeatable: None,
            };
            let scan = LogicalScan {
                source: ScanSource::Sample { table: table.clone(), sample: Box::new(sample.clone()) },
                ..base_scan.clone()
            };
            (scan, sample)
        };
        let (sys_scan, sys_sample) = mk_sample(SampleMethod::System, 10.0);
        let sys = sample_scan_node(&st, &sys_scan, &table, &sys_sample, Vec::new(), Vec::new(), 100.0)?;
        // PG 18.7 `cost_samplescan` for SYSTEM 10% on 10 pages / 100 rows:
        // random_page_cost(4.0) * 1 page + cpu_tuple_cost(0.01) * 10 rows = 4.10.
        assert!((sys.est.total_cost - 4.10).abs() < 1e-6, "got {}", sys.est.total_cost);
        assert!((sys.est.rows - 10.0).abs() < 1e-6, "got {}", sys.est.rows);

        let (bern_scan, bern_sample) = mk_sample(SampleMethod::Bernoulli, 10.0);
        let bern = sample_scan_node(&st, &bern_scan, &table, &bern_sample, Vec::new(), Vec::new(), 100.0)?;
        // PG 18.7 `cost_samplescan` for BERNOULLI 10% on 10 pages / 100 rows:
        // seq_page_cost(1.0) * 10 pages + cpu_tuple_cost(0.01) * 10 rows = 10.10.
        assert!((bern.est.total_cost - 10.10).abs() < 1e-6, "got {}", bern.est.total_cost);
        assert!((bern.est.rows - 10.0).abs() < 1e-6, "got {}", bern.est.rows);

        // Also check `choose` routes `ScanSource::Sample` through `sample_scan_node` and clamps pages/rows to 1.
        let (tiny_scan, _) = mk_sample(SampleMethod::System, 0.0);
        let tiny = choose_scan(&mut st, &tiny_scan, &Wanted::default())?;
        assert!((tiny.est.total_cost - 4.01).abs() < 1e-6, "got {}", tiny.est.total_cost);
        assert!((tiny.est.rows - 1.0).abs() < 1e-6, "got {}", tiny.est.rows);
        Ok(())
    }

    #[test]
    fn bitmap_candidates_clears_ordering_on_non_ordered() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let id = index_oid(&env, tbl, "t_pkey").ok_or_else(|| PgError::internal("missing t_pkey"))?;
        let idx = env.snapshot().index(id).ok_or_else(|| PgError::internal("missing index"))?;
        let key = SortKeySpec { expr: col(1, TypeId::INT4), descending: false, nulls_first: false, collation: 0, using_op: None };
        let c = Candidate {
            idx,
            predicate: Vec::new(),
            m: None,
            only: None,
            ordering: vec![key.clone()],
            dir: ScanDirection::Forward,
            ordered: false,
        };
        let ordered_c = Candidate { ordered: true, ..c.clone() };
        let out_wanted = bitmap_candidates(&[c.clone(), ordered_c.clone()], true);
        assert!(out_wanted[0].ordering.is_empty());
        assert_eq!(out_wanted[1].ordering, vec![key.clone()]);
        let out_unordered = bitmap_candidates(&[c, ordered_c], false);
        assert_eq!(out_unordered[0].ordering, vec![key.clone()]);
        assert_eq!(out_unordered[1].ordering, vec![key]);
        Ok(())
    }

    #[test]
    fn best_way_offers_seq_scan_when_loops_is_some() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let options = PlanOptions { enable_indexscan: false, enable_bitmapscan: false, ..PlanOptions::default() };
        let ctx = ctx_for(&env, options);
        let st = PlannerState::new(&ctx);
        let rel = RelEstimate::of(&st, tbl)?.ok_or_else(|| PgError::internal("missing rel estimate"))?;
        let scan = table_scan(tbl, Vec::new());
        let wanted = Wanted { loops: Some(5.0), ..Wanted::default() };
        let way = best_way(st.ctx.env, &st.ctx.options, &st.subplans, &scan, &wanted, &rel, &[], &[], None, Vec::new());
        assert!(matches!(way, Some(Way::Seq)));
        Ok(())
    }

    #[test]
    fn empty_quals_allows_whole_index_bitmap_when_seq_and_index_disabled() -> Result<()> {
        let (_kv, env, tbl) = fixture()?;
        let options = PlanOptions { enable_seqscan: false, enable_indexscan: false, ..PlanOptions::default() };
        let ctx = ctx_for(&env, options);
        let mut st = PlannerState::new(&ctx);
        let mut scan = table_scan(tbl, Vec::new());
        scan.reads = Some(crate::logical::ScanReads { columns: vec![1], ..Default::default() });
        let ScanSource::Table { table, .. } = scan.source.clone() else {
            return Err(PgError::internal("expected table scan"));
        };
        let list = choices(&mut st, &scan, &table, &[], None)?;
        let bitmap = list.iter().find(|c| matches!(c.pick, Pick::Bitmap));
        assert!(bitmap.is_some_and(|c| c.disabled == 0), "expected enabled whole-index bitmap choice, got {list:?}");
        // Non-empty quals with empty wanted keys keep ordering so filtered catalog scans with
        // unpassed plain-column ORDER BY (`btree_index:529`) do not emit a whole-index bitmap.
        let filtered = LogicalScan { quals: vec![op("<>", col(1, TypeId::INT4), int4(1))], ..scan };
        let filtered_list = choices(&mut st, &filtered, &table, &[], None)?;
        assert!(
            filtered_list.iter().all(|c| !matches!(c.pick, Pick::Bitmap)),
            "unexpected whole-index bitmap for filtered scan with empty wanted keys: {filtered_list:?}"
        );
        Ok(())
    }

    #[test]
    fn name_any_text_array_classifies_const_and_filters_overlong_elements() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let col_name = BoundExpr::column(0, 1, 1, TypeId::of(oids::NAME));
        let op_name_eq_text = OpRef {
            op: 254,
            proc: 247,
            name: "=".to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        let mk_any = |right: BoundExpr| {
            BoundExpr::new(
                ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                    op: op_name_eq_text.clone(),
                    use_or: true,
                    left: col_name.clone(),
                    right,
                })),
                TypeId::BOOL,
            )
        };
        let key_of = |e: &BoundExpr| scan_column(e, 1).map(|(a, ty)| (KeyIdentity::Column(a), ty));

        // Constant text[] is classified for `name` key (`subselect:3194`).
        let ok_arr = construct(oids::TEXT, vec![Datum::Text("RFAAAA".into()), Datum::Text("VJAAAA".into())], false)
            .map_err(|e| PgError::internal(e.to_string()))?;
        let ok_const = BoundExpr::constant(Datum::Array(Box::new(ok_arr)), TypeId::of(oids::TEXT_ARRAY));
        let info = classify(&env, &mk_any(ok_const.clone()), 1, 0, false, &key_of);
        assert_eq!(info.as_ref().and_then(|q| q.cmp), Some(Cmp::AnyEq));
        let kept = resized_array(&env, &ok_const, oids::NAME).ok_or_else(|| PgError::internal("missing array"))?;
        assert_eq!(kept, ok_const);

        // Overlong (>63-byte) elements are dropped so executor casts cannot truncate into false matches.
        let overlong = "a".repeat(64);
        let mixed_arr = construct(oids::TEXT, vec![Datum::Text(overlong), Datum::Text("ok".into()), Datum::Null], false)
            .map_err(|e| PgError::internal(e.to_string()))?;
        let mixed_const = BoundExpr::constant(Datum::Array(Box::new(mixed_arr)), TypeId::of(oids::TEXT_ARRAY));
        let filtered = resized_array(&env, &mixed_const, oids::NAME).ok_or_else(|| PgError::internal("missing filtered"))?;
        let ExprKind::Const(Datum::Array(arr)) = filtered.kind else {
            return Err(PgError::internal("expected constant array"));
        };
        assert_eq!(arr.items, vec![Datum::Text("ok".into()), Datum::Null]);

        // Non-constant text[] is rejected to avoid truncation hazard at runtime.
        let non_const = BoundExpr::new(
            ExprKind::Array(Box::new(ArrayExpr {
                elements: vec![BoundExpr::constant(Datum::Text("RFAAAA".into()), TypeId::TEXT)],
                elem_type: oids::TEXT,
                multidims: false,
            })),
            TypeId::of(oids::TEXT_ARRAY),
        );
        assert!(classify(&env, &mk_any(non_const), 1, 0, false, &key_of).is_none());
        Ok(())
    }
}
