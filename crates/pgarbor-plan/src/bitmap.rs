//! Bitmap scans: the access path for index methods that return rowids in no useful order.
//!
//! A conjunct of the scan becomes an [`IndexProbe`] when
//! * one side is an index key (a column, or the key expression of an expression index) and the other
//!   side is computable before the scan starts (`index::value_ok`);
//! * the operator (or its commutator, when the key is on the right) has a search strategy in the operator
//!   family of the key, and the key's [`KeyRule`] answers that strategy.
//!
//! Everything else stays in the filter, so an operator the index does not know is never lost. A partial
//! index is used only when the quals of the scan imply its predicate.
//!
//! `key OP ANY (array)` is one search per element. Only BRIN takes the array as a whole, so with the other
//! methods it is left to the filter when the index also answers a condition with a single value.
//!
//! `crate::bitmap_paths` compares the costs of the searches found here, and combines them with each other and with
//! those of btree indexes.
use crate::index::strip_collate;

use pgarbor_catalog::index_am::{distance_strategy, key_rule, search_strategy, KeyRule};
use pgarbor_catalog::model::{IndexMethod, StoredExpr};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::binder::stored::bind_stored_expr;
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef, ScalarArrayOp};
use pgarbor_sql::source::SourceMap;
use pgarbor_types::context::IoConfig;
use pgarbor_types::{oids, registry, TypeEnv, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::proof::implied;
use crate::index::{coerce_value, implied_prefix_test, index_ref, value_ok};
use crate::plan::{
    BitmapIndexScan, Estimate, IndexProbe, MethodSearch, NodeKind, OutCol, PlanNode, ProbeTest, SortKeySpec, TableRef,
};
use crate::simplify::{simplify_expr, split_conjuncts};

/// One key column of a candidate index.
struct Key {
    column: u16,
    ty: TypeId,
    opclass: Oid,
    rule: KeyRule,
    /// The key as it appears in the quals of the scan.
    expr: BoundExpr,
}

/// An index whose keys can be compared with the quals of the scan.
struct Candidate<'c> {
    index: &'c Index,
    keys: Vec<Key>,
    /// Conjuncts of the predicate of a partial index.
    predicate: Vec<BoundExpr>,
}

/// The conditions of a qual list that one index answers.
struct Match {
    /// Position in the candidate list.
    candidate: usize,
    probes: Vec<IndexProbe>,
    /// The matched conditions, key on the left (`Index Cond`), by key column.
    conds: Vec<BoundExpr>,
    /// The matched conditions as the query wrote them, then the parts of the index predicate they do
    /// not imply (`Recheck Cond`).
    recheck: Vec<BoundExpr>,
    /// Positions of the matched conjuncts in the qual list.
    used: Vec<usize>,
}

/// Whether an index with this predicate holds all that a scan reads.
type Covers<'a> = dyn Fn(&PlannerState, &Index, &[BoundExpr]) -> bool + 'a;

/// A search of an index of another method than btree.
pub(crate) struct Searched<'c> {
    pub index: &'c Index,
    pub node: PlanNode,
    /// The conditions as the index has them.
    pub conds: Vec<BoundExpr>,
    /// Conjuncts of the predicate of a partial index.
    pub predicate: Vec<BoundExpr>,
    /// The conditions it answers.
    pub matched: Vec<BoundExpr>,
    /// The same, then the parts of a partial index predicate they do not imply.
    pub recheck: Vec<BoundExpr>,
}

/// The search of each index of another method than btree that answers one of `quals`, or is read whole because it
/// holds all that is read (`covers`).
pub(crate) fn searches<'c>(
    st: &mut PlannerState<'c>,
    table: &TableRef,
    rt: u32,
    quals: &[BoundExpr],
    vars: &[BoundExpr],
    covers: Option<&Covers>,
) -> Result<Vec<Searched<'c>>> {
    let env: &'c CatalogEnv = st.ctx.env;
    let mut out = Vec::new();
    for c in candidates(st, table, rt, quals)? {
        let one = std::slice::from_ref(&c);
        let found = best_match(env, one, quals, rt);
        let whole = || {
            let usable = c.predicate.is_empty() && c.keys.first().is_some_and(|k| k.rule == KeyRule::Scan);
            let covered = usable && covers.is_some_and(|f| f(st, c.index, &c.predicate));
            covered.then(|| Match { candidate: 0, probes: Vec::new(), conds: Vec::new(), recheck: Vec::new(), used: Vec::new() })
        };
        let Some(m) = found.or_else(whole) else { continue };
        let matched = m.used.iter().filter_map(|&pos| quals.get(pos).cloned()).collect();
        let (recheck, conds) = (m.recheck.clone(), m.conds.clone());
        let node = index_node(st, one, m, table, vars);
        out.push(Searched { index: c.index, node, conds, predicate: c.predicate, matched, recheck });
    }
    Ok(out)
}

/// A scan of an index of another method than btree that returns its rows one at a time (PG `build_index_paths` for
/// a method with `amgettuple`).
pub(crate) struct Direct<'c> {
    pub index: &'c Index,
    pub search: MethodSearch,
    /// The conditions as the index has them.
    pub conds: Vec<BoundExpr>,
    /// Conjuncts of the predicate of a partial index.
    pub predicate: Vec<BoundExpr>,
    /// Conditions of the scan that `conds` and the predicate leave to test.
    pub left: Vec<BoundExpr>,
}

/// The scan of each such index that has a use: it answers one of `quals`, gives the rows in the order `keys`, or holds
/// all that is read (`covers`). `keys` are simplified like the conditions; `all` are all conditions of the scan.
pub(crate) fn direct_scans<'c>(
    st: &mut PlannerState<'c>,
    table: &TableRef,
    rt: u32,
    quals: &[BoundExpr],
    all: &[BoundExpr],
    keys: &[SortKeySpec],
    covers: &Covers,
) -> Result<Vec<Direct<'c>>> {
    let env: &'c CatalogEnv = st.ctx.env;
    // These methods search for one value at a time. A bitmap scan takes the elements of an array one after the other.
    let quals: Vec<BoundExpr> = quals.iter().filter(|q| !matches!(q.kind, ExprKind::ScalarArrayOp(_))).cloned().collect();
    let mut out = Vec::new();
    for c in candidates(st, table, rt, all)? {
        if !matches!(c.index.method, IndexMethod::Hash | IndexMethod::Gist | IndexMethod::SpGist) {
            continue;
        }
        let found = best_match(env, std::slice::from_ref(&c), &quals, rt);
        // Without a condition every row has to have an entry.
        if found.is_none() && !c.keys.first().is_some_and(|k| k.rule == KeyRule::Scan) {
            continue;
        }
        let by_distance: Option<Vec<BoundExpr>> = keys.iter().map(|k| distance(env, &c.keys, k, rt)).collect();
        let order_by = by_distance.unwrap_or_default();
        // pgvector HNSW/IVFFlat indexes only answer ORDER BY <distance_op> queries.
        if pgarbor_catalog::index_am::vector_am_of(env, c.index.user_am).is_some() && order_by.is_empty() {
            continue;
        }
        if found.is_none() && order_by.is_empty() && c.predicate.is_empty() && !covers(st, c.index, &c.predicate) {
            continue;
        }
        let (probes, conds, matched) = match found {
            Some(m) => (m.probes, m.conds, m.used.iter().filter_map(|&pos| quals.get(pos).cloned()).collect()),
            None => (Vec::new(), Vec::new(), Vec::new()),
        };
        let left = all.iter().filter(|q| !matched.contains(q) && !implied(env, &c.predicate, q)).cloned().collect();
        out.push(Direct { index: c.index, search: MethodSearch { probes, order_by, backward: c.index.method == IndexMethod::Hash }, conds, predicate: c.predicate, left });
    }
    Ok(out)
}

/// `key OP value` for a sort key that is the distance of one of `keys` from a value (PG `match_clause_to_ordering_op`).
/// The rows come nearest first, so no other direction will do.
fn distance(env: &CatalogEnv, keys: &[Key], wanted: &SortKeySpec, rt: u32) -> Option<BoundExpr> {
    if wanted.descending || wanted.nulls_first || wanted.using_op.is_some() {
        return None;
    }
    let ExprKind::Op(o) = &wanted.expr.kind else { return None };
    let [left, right] = o.args.as_slice() else { return None };
    keys.iter().find_map(|k| {
        let is_key = |e: &BoundExpr| strip_collate(e) == strip_collate(&k.expr);
        let (op, key, value) = if is_key(left) {
            (o.op.clone(), left, right)
        } else if is_key(right) {
            (commuted(env, &o.op)?, right, left)
        } else {
            return None;
        };
        distance_strategy(env, k.opclass, op.op)?;
        let cond = OpExpr { op, args: vec![key.clone(), value.clone()] };
        value_ok(value, rt, false).then(|| BoundExpr::new(ExprKind::Op(Box::new(cond)), wanted.expr.ty))
    })
}

/// Slots of a bitmap node (`plan::BitmapIndexScan`).
pub(crate) fn bitmap_out() -> Vec<OutCol> {
    [("first", TypeId::INT8), ("last", TypeId::INT8), ("recheck", TypeId::BOOL)]
        .into_iter()
        .map(|(name, ty)| OutCol { name: name.to_string(), ty })
        .collect()
}

fn index_node(st: &PlannerState, all: &[Candidate], m: Match, table: &TableRef, vars: &[BoundExpr]) -> PlanNode {
    let sel: f64 = m.conds.iter().map(|c| cost::selectivity(c).unwrap_or(1.0)).product();
    let rows = (st.ctx.options.default_table_rows * sel).max(1.0);
    let node = BitmapIndexScan {
        table: table.clone(),
        index: index_ref(all[m.candidate].index),
        probes: m.probes,
        bounds: None,
        index_cond: m.conds,
        tested: Vec::new(),
    };
    let mut n = st.new_node(NodeKind::BitmapIndexScan(node), bitmap_out());
    n.vars = vars.to_vec();
    n.est = Estimate { startup_cost: 0.0, total_cost: cost::random_page_cost() + rows * cost::cpu_index_tuple_cost(), rows, width: 0 };
    n
}

// ------------------------------------------------------------------------------------ candidates

/// Valid indexes of the table with a method other than btree whose predicate the quals imply.
fn candidates<'c>(st: &mut PlannerState<'c>, table: &TableRef, rt: u32, quals: &[BoundExpr]) -> Result<Vec<Candidate<'c>>> {
    let env: &'c CatalogEnv = st.ctx.env;
    let mut out = Vec::new();
    'next: for index in crate::system_index::indexes_of(env, table.oid) {
        if !index.valid
            || !env.index_covers_snapshot(index)
            || index.stale_keys(env).is_some()
            || index.method == IndexMethod::Btree
            || index.key_columns().iter().any(|k| key_rule(env, k.opclass).is_none_or(|r| r == KeyRule::Ordered))
        {
            continue;
        }
        let mut predicate = Vec::new();
        if let Some(pred) = &index.predicate {
            let Some(pred) = key_expr(st, pred, table.oid, rt)? else { continue };
            predicate = split_conjuncts(pred);
            if !predicate.iter().all(|p| implied(env, quals, p)) {
                continue;
            }
        }
        let mut keys = Vec::new();
        for (i, k) in index.key_columns().iter().enumerate() {
            let expr = match (k.column, &k.expr) {
                (Some(attnum), _) if attnum > 0 => BoundExpr::column(0, rt, attnum, k.type_id),
                (_, Some(stored)) => match key_expr(st, stored, table.oid, rt)? {
                    Some(e) => e,
                    None => continue 'next,
                },
                _ => continue 'next,
            };
            if let Some(rule) = key_rule(env, k.opclass) {
                keys.push(Key { column: i as u16, ty: k.type_id, opclass: k.opclass, rule, expr });
            }
        }
        out.push(Candidate { index, keys, predicate });
    }
    Ok(out)
}

/// Stored index expression as it looks in a qual of range-table entry `rt`: bound, then simplified like
/// the quals. `None` when the text no longer binds to the objects it was stored with (the index is
/// then not used by the scan; it is still maintained).
pub(crate) fn key_expr(st: &mut PlannerState, stored: &StoredExpr, table: Oid, rt: u32) -> Result<Option<BoundExpr>> {
    let bound = {
        let ctx = BindContext {
            env: st.ctx.env,
            session: BindSession { database: String::new() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new(&stored.sql);
        let mut binder = Binder::new(&ctx, &src);
        match bind_stored_expr(&mut binder, stored, table, ExprCtx::index_expr()) {
            Ok(e) => e,
            Err(_) => return Ok(None),
        }
    };
    let known = |oid: Oid| oid < FIRST_NORMAL_OID || stored.depends_on.iter().any(|d| d.oid == oid);
    let foreign = bound.any(&mut |e| match &e.kind {
        ExprKind::FuncCall(f) => !known(f.func),
        ExprKind::Op(o) => !known(o.op.op),
        _ => false,
    });
    if foreign {
        return Ok(None);
    }
    let moved = bound.transform(&mut |mut e: BoundExpr| {
        if let ExprKind::Column(c) = &mut e.kind {
            c.rt_index = rt;
        }
        Ok(e)
    })?;
    simplify_expr(st, moved).map(Some)
}

// -------------------------------------------------------------------------------------- matching

/// Best index for an AND-ed list of conditions: entries per value (GIN, hash) beat range summaries (BRIN), then more
/// conditions beat fewer, then the first index by OID.
fn best_match(env: &CatalogEnv, all: &[Candidate], quals: &[BoundExpr], rt: u32) -> Option<Match> {
    let mut best: Option<((bool, usize), Match)> = None;
    for (candidate, c) in all.iter().enumerate() {
        let mut hits: Vec<(&Key, usize, Hit)> = Vec::new();
        // Positions of the conjuncts that are searched for by a weaker condition.
        let mut weakened = Vec::new();
        for (pos, q) in quals.iter().enumerate() {
            let implied = implied_prefix_test(q);
            if implied.is_some() {
                weakened.push(pos);
            }
            let q = implied.as_ref().unwrap_or(q);
            hits.extend(c.keys.iter().find_map(|k| probe(env, k, q, rt).map(|hit| (k, pos, hit))));
        }
        // One search per array element costs more than it saves next to a condition that takes one search.
        // GiST and SP-GiST read the same entries for both.
        if hits.iter().any(|(_, _, h)| !h.per_element) {
            hits.retain(|(k, _, h)| !h.per_element || k.rule == KeyRule::Scan);
        }
        if hits.is_empty() {
            continue;
        }
        hits.sort_by_key(|(k, _, _)| k.column);
        let score = (hits.iter().any(|(k, _, _)| !k.rule.summarizes_values()), hits.len());
        if best.as_ref().is_some_and(|(s, _)| score <= *s) {
            continue;
        }
        let mut m = Match { candidate, probes: Vec::new(), conds: Vec::new(), recheck: Vec::new(), used: Vec::new() };
        for (k, pos, hit) in hits {
            m.probes.push(IndexProbe { column: k.column, test: hit.test });
            m.conds.push(hit.cond);
            if !weakened.contains(&pos) {
                m.recheck.push(quals[pos].clone());
                m.used.push(pos);
            }
        }
        let unproven: Vec<BoundExpr> = c.predicate.iter().filter(|p| !implied(env, &m.recheck, p)).cloned().collect();
        m.recheck.extend(unproven);
        best = Some((score, m));
    }
    best.map(|(_, m)| m)
}

/// A condition an index key answers.
struct Hit {
    test: ProbeTest,
    /// The condition with the key on the left.
    cond: BoundExpr,
    /// `key OP ANY (array)` for a method that searches one value at a time (no `amsearcharray`).
    per_element: bool,
}

/// Whether an operator finds the same rows in entries kept in code point order: an ICU collation changes the
/// order, and a nondeterministic one what is equal.
fn reads_code_point_order(env: &CatalogEnv, op: &OpRef) -> bool {
    op.collation == 0
        || (!matches!(op.name.as_str(), "<" | "<=" | ">" | ">=")
            && env.collation_info(op.collation).is_some_and(|c| c.deterministic))
}

/// The search of key `k` that qual `q` asks for.
fn probe(env: &CatalogEnv, k: &Key, q: &BoundExpr, rt: u32) -> Option<Hit> {
    let is_key = |e: &BoundExpr| strip_collate(e) == strip_collate(&k.expr);
    match &q.kind {
        ExprKind::Op(o) if o.args.len() == 2 && reads_code_point_order(env, &o.op) => {
            let (op, key, value) = if is_key(&o.args[0]) {
                (o.op.clone(), &o.args[0], &o.args[1])
            } else if is_key(&o.args[1]) {
                (commuted(env, &o.op)?, &o.args[1], &o.args[0])
            } else {
                return None;
            };
            let strategy = search_strategy(env, k.opclass, op.op).filter(|s| k.rule.answers(*s))?;
            if !value_ok(value, rt, false) {
                return None;
            }
            let operand = match probe_value(env, k, value) {
                Some(operand) => operand,
                // A minmax summary holds the key's own values. A value of another type is compared by the operator
                // of the family, which the search does not evaluate: it keeps every range that has values, and the
                // filter still checks each row.
                None if k.rule.summarizes_values() => value.clone(),
                None => return None,
            };
            let cond = OpExpr { op: op.clone(), args: vec![key.clone(), value.clone()] };
            Some(Hit {
                test: ProbeTest::Op { op, strategy, value: operand },
                cond: BoundExpr::new(ExprKind::Op(Box::new(cond)), q.ty),
                per_element: false,
            })
        }
        ExprKind::ScalarArrayOp(s) if s.use_or && is_key(&s.left) && reads_code_point_order(env, &s.op) => any_probe(env, k, s, rt).map(|test| Hit {
            test,
            cond: q.clone(),
            per_element: !k.rule.summarizes_values(),
        }),
        ExprKind::NullTest(n) if !n.row_semantics && is_key(&n.arg) && k.rule.answers_null_tests() => {
            Some(Hit { test: ProbeTest::Null(n.is_null), cond: q.clone(), per_element: false })
        }
        _ => None,
    }
}

/// `key OP ANY (array)`: a search for each element of the array.
fn any_probe(env: &CatalogEnv, k: &Key, s: &ScalarArrayOp, rt: u32) -> Option<ProbeTest> {
    let strategy = search_strategy(env, k.opclass, s.op.op).filter(|st| k.rule.answers(*st))?;
    let elem = env.type_info(registry::base_type(env, s.right.ty.oid))?.elem;
    if !takes_operand(env, k, elem) || !value_ok(&s.right, rt, false) {
        return None;
    }
    Some(ProbeTest::AnyOf { op: s.op.clone(), strategy, values: s.right.clone() })
}

/// Whether a search of key `k` takes operands of type `ty` as they are.
fn takes_operand(env: &CatalogEnv, k: &Key, ty: Oid) -> bool {
    match k.rule {
        KeyRule::Ordered | KeyRule::Compared => false,
        KeyRule::Hash | KeyRule::HashBy | KeyRule::MinMax | KeyRule::MinMaxMulti | KeyRule::Bloom => same_encoding(env, ty, k.ty.oid),
        KeyRule::GinArray => {
            let elem = |oid: Oid| env.type_info(registry::base_type(env, oid)).map(|i| i.elem).filter(|e| *e != 0);
            elem(ty).zip(elem(k.ty.oid)).is_some_and(|(v, key)| same_encoding(env, v, key))
        }
        // The search does not look at the value (Scan), or the operators of the class take fixed types
        // (jsonb, text, text[]).
        KeyRule::Scan | KeyRule::GinJsonb | KeyRule::GinJsonbPath => true,
        // `@@` takes a tsquery on the right; any other type is left to the filter.
        KeyRule::TsVector => registry::base_type(env, ty) == oids::TSQUERY,
    }
}

/// The operand in the form the key's search expects, `None` when the comparison has no equivalent on the
/// type of the key.
fn probe_value(env: &CatalogEnv, k: &Key, value: &BoundExpr) -> Option<BoundExpr> {
    if takes_operand(env, k, value.ty.oid) {
        return Some(value.clone());
    }
    match k.rule {
        KeyRule::Hash | KeyRule::MinMax | KeyRule::MinMaxMulti | KeyRule::Bloom => coerce_value(env, value, TypeId::of(registry::base_type(env, k.ty.oid))),
        _ => None,
    }
}

/// Values of the two types that are equal have the same key encoding.
fn same_encoding(env: &dyn TypeEnv, a: Oid, b: Oid) -> bool {
    let plain = |oid: Oid| match registry::base_type(env, oid) {
        oids::VARCHAR => oids::TEXT,
        other => other,
    };
    plain(a) == plain(b)
}

/// The operator with its operands swapped, for operators that have one.
pub(crate) fn commuted(env: &CatalogEnv, op: &OpRef) -> Option<OpRef> {
    let c = env.operator_info(env.operator_info(op.op)?.commutator)?;
    Some(OpRef { op: c.oid, proc: c.proc, name: c.name, volatility: op.volatility, strict: op.strict, collation: op.collation })
}
