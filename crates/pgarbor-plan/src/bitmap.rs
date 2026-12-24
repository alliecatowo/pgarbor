//! Bitmap scans: the access path for index methods that return rowids in no useful order.
//!
//! A conjunct of the scan becomes an [`IndexProbe`] when
//! * one side is an index key (a column, or the key expression of an expression index) and the other
//!   side is computable before the scan starts (`index::value_ok`);
//! * the operator (or its commutator, when the key is on the right) has a search strategy in the operator
//!   family of the key, and the key's [`KeyRule`] answers that strategy.
//! Everything else stays in the filter, so an operator the index does not know is never lost. A partial
//! index is used only when the quals of the scan imply its predicate.
//!
//! `key OP ANY (array)` is one search per element. Only BRIN takes the array as a whole, so with the other
//! methods it is left to the filter when the index also answers a condition with a single value.
//!
//! `a OR b` uses an index when every arm does: the arms become the children of a `BitmapOr`.
//!
//! Choice among several matching indexes (there are no statistics): entries per value (GIN, hash) beat
//! range summaries (BRIN), then more conditions beat fewer, then the first index by OID.
use crate::index::strip_collate;
use std::ops::Range;

use pgarbor_catalog::index_am::{key_rule, search_strategy, KeyRule};
use pgarbor_catalog::model::{IndexMethod, StoredExpr};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::binder::stored::bind_stored_expr;
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind, OpExpr, OpRef, ScalarArrayOp};
use pgarbor_sql::source::SourceMap;
use pgarbor_types::catalog_data::{builtin_operator, Volatility};
use pgarbor_types::context::IoConfig;
use pgarbor_types::{oids, registry, TypeEnv, TypeId};

use crate::context::PlannerState;
use crate::cost;
use pgarbor_sql::predicate::implied_by;
use crate::index::{coerce_value, index_ref, value_ok};
use crate::logical::LogicalScan;
use crate::plan::{
    BitmapHeapScan, BitmapIndexScan, Estimate, IndexProbe, NodeKind, OutCol, PlanNode, ProbeTest, TableRef,
};
use crate::simplify::{make_and, simplify_expr, split_conjuncts};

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

/// The bitmap scan of `scan`, or `None` when no index method other than btree answers a qual.
pub(crate) fn bitmap_scan(
    st: &mut PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    out: &[OutCol],
    vars: &[BoundExpr],
    base: f64,
) -> Result<Option<PlanNode>> {
    let candidates = candidates(st, table, scan.rt_index, &scan.quals)?;
    if candidates.is_empty() {
        return Ok(None);
    }
    let quals = &scan.quals;
    let env: &CatalogEnv = st.ctx.env;
    let rt = scan.rt_index;
    let (source, recheck, rest) = match best_match(env, &candidates, quals, rt) {
        Some(m) => {
            let rest = unused(quals, &m.used);
            let recheck = m.recheck.clone();
            (index_node(st, &candidates, m, table, vars), recheck, rest)
        }
        None => match or_match(env, &candidates, quals, rt) {
            Some((pos, arms, exact)) => {
                let recheck = BoundExpr::or_all(arms.iter().map(|m| BoundExpr::and_all(m.recheck.clone())).collect());
                let inputs: Vec<PlanNode> =
                    arms.into_iter().map(|m| index_node(st, &candidates, m, table, vars)).collect();
                let mut node = st.new_node(NodeKind::BitmapOr(inputs), bitmap_out());
                node.est = combined(&node);
                // An arm with a condition the index does not know leaves the whole OR in the filter.
                let rest = if exact { unused(quals, &[pos]) } else { quals.clone() };
                (node, vec![recheck], rest)
            }
            None => return Ok(None),
        },
    };
    // A row that passes the recheck passes every condition the recheck implies.
    let rest: Vec<BoundExpr> =
        rest.into_iter().filter(|q| q.volatility() != Volatility::Immutable || !implied_by(&recheck, q)).collect();
    let width = cost::output_width(out);
    let rows = cost::estimate_scan_rows(st, scan)?;
    let fetched = source.est.rows.min(base).max(1.0);
    let pages = (base * f64::from(width) / 8192.0).max(1.0).min(fetched);
    let startup = source.est.total_cost;
    let cpu = cost::CPU_TUPLE_COST + (recheck.len() + rest.len()) as f64 * cost::CPU_OPERATOR_COST;
    let node = BitmapHeapScan {
        table: table.clone(),
        source,
        recheck,
        filter: make_and(rest),
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; out.len()],
    };
    let mut n = st.new_node(NodeKind::BitmapHeapScan(Box::new(node)), out.to_vec());
    n.vars = vars.to_vec();
    n.est = Estimate {
        startup_cost: startup,
        total_cost: startup + pages * cost::RANDOM_PAGE_COST + fetched * cpu,
        rows,
        width,
    };
    Ok(Some(n))
}

/// A search of an index of another method than btree.
pub(crate) struct Searched {
    pub node: PlanNode,
    /// The conditions it answers.
    pub matched: Vec<BoundExpr>,
    /// The same, then the parts of a partial index predicate they do not imply.
    pub recheck: Vec<BoundExpr>,
}

/// The best search for rows that pass `quals`, if an index of another method than btree answers one of them.
pub(crate) fn search_for(
    st: &mut PlannerState,
    table: &TableRef,
    rt: u32,
    quals: &[BoundExpr],
    vars: &[BoundExpr],
) -> Result<Option<Searched>> {
    let candidates = candidates(st, table, rt, quals)?;
    let Some(m) = best_match(st.ctx.env, &candidates, quals, rt) else { return Ok(None) };
    let matched = m.used.iter().filter_map(|&pos| quals.get(pos).cloned()).collect();
    let recheck = m.recheck.clone();
    Ok(Some(Searched { node: index_node(st, &candidates, m, table, vars), matched, recheck }))
}

/// Whether a search reads little more than the entries of matching rows. The other methods read an entry of
/// every row (or range of rows), too much to repeat for each outer row of a join.
fn reads_matches_only(rule: KeyRule) -> bool {
    match rule {
        KeyRule::Hash | KeyRule::HashBy | KeyRule::GinArray | KeyRule::GinJsonb | KeyRule::GinJsonbPath => true,
        KeyRule::Ordered | KeyRule::Compared | KeyRule::MinMax | KeyRule::Scan | KeyRule::TsVector => false,
    }
}

/// Whether an index worth searching once per outer row answers one of the conditions of `quals` at positions
/// `wanted`.
pub(crate) fn answers_any(
    st: &mut PlannerState,
    table: &TableRef,
    rt: u32,
    quals: &[BoundExpr],
    wanted: Range<usize>,
) -> Result<bool> {
    let mut candidates = candidates(st, table, rt, quals)?;
    candidates.retain(|c| c.keys.iter().all(|k| reads_matches_only(k.rule)));
    let env: &CatalogEnv = st.ctx.env;
    Ok(match best_match(env, &candidates, quals, rt) {
        Some(m) => m.used.iter().any(|pos| wanted.contains(pos)),
        None => or_match(env, &candidates, quals, rt).is_some_and(|(pos, ..)| wanted.contains(&pos)),
    })
}

fn unused(quals: &[BoundExpr], used: &[usize]) -> Vec<BoundExpr> {
    quals.iter().enumerate().filter(|(i, _)| !used.contains(i)).map(|(_, q)| q.clone()).collect()
}

/// Slots of a bitmap node (`plan::BitmapIndexScan`).
pub(crate) fn bitmap_out() -> Vec<OutCol> {
    [("first", TypeId::INT8), ("last", TypeId::INT8), ("recheck", TypeId::BOOL)]
        .into_iter()
        .map(|(name, ty)| OutCol { name: name.to_string(), ty })
        .collect()
}

fn combined(node: &PlanNode) -> Estimate {
    node.children().iter().fold(Estimate { startup_cost: 0.0, total_cost: 0.0, rows: 0.0, width: 0 }, |mut e, c| {
        e.total_cost += c.est.total_cost;
        e.rows += c.est.rows;
        e
    })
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
    n.est = Estimate { startup_cost: 0.0, total_cost: cost::RANDOM_PAGE_COST + rows * cost::CPU_INDEX_TUPLE_COST, rows, width: 0 };
    n
}

// ------------------------------------------------------------------------------------ candidates

/// Valid indexes of the table with a method other than btree whose predicate the quals imply.
fn candidates<'c>(st: &mut PlannerState<'c>, table: &TableRef, rt: u32, quals: &[BoundExpr]) -> Result<Vec<Candidate<'c>>> {
    let env: &'c CatalogEnv = st.ctx.env;
    let mut out = Vec::new();
    'next: for index in env.snapshot().indexes_of(table.oid) {
        if !index.valid
            || index.stale_citext_fold(env)
            || index.method == IndexMethod::Btree
            || index.key_columns().iter().any(|k| key_rule(env, k.opclass).is_none_or(|r| r == KeyRule::Ordered))
        {
            continue;
        }
        let mut predicate = Vec::new();
        if let Some(pred) = &index.predicate {
            let Some(pred) = key_expr(st, pred, table.oid, rt)? else { continue };
            predicate = split_conjuncts(pred);
            if !predicate.iter().all(|p| implied_by(quals, p)) {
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

/// Best index for an AND-ed list of conditions (module docs, "Choice").
fn best_match(env: &CatalogEnv, all: &[Candidate], quals: &[BoundExpr], rt: u32) -> Option<Match> {
    let mut best: Option<((bool, usize), Match)> = None;
    for (candidate, c) in all.iter().enumerate() {
        let mut hits: Vec<(&Key, usize, Hit)> = Vec::new();
        for (pos, q) in quals.iter().enumerate() {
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
        let score = (hits.iter().any(|(k, _, _)| k.rule != KeyRule::MinMax), hits.len());
        if best.as_ref().is_some_and(|(s, _)| score <= *s) {
            continue;
        }
        let mut m = Match { candidate, probes: Vec::new(), conds: Vec::new(), recheck: Vec::new(), used: Vec::new() };
        for (k, pos, hit) in hits {
            m.probes.push(IndexProbe { column: k.column, test: hit.test });
            m.conds.push(hit.cond);
            m.recheck.push(quals[pos].clone());
            m.used.push(pos);
        }
        let unproven: Vec<BoundExpr> = c.predicate.iter().filter(|p| !implied_by(&m.recheck, p)).cloned().collect();
        m.recheck.extend(unproven);
        best = Some((score, m));
    }
    best.map(|(_, m)| m)
}

/// First OR conjunct every arm of which has an index: its position, one match per arm, and whether
/// the matches cover the arms completely.
fn or_match(env: &CatalogEnv, all: &[Candidate], quals: &[BoundExpr], rt: u32) -> Option<(usize, Vec<Match>, bool)> {
    quals.iter().enumerate().find_map(|(pos, q)| {
        let ExprKind::Bool(b) = &q.kind else { return None };
        if b.op != BoolOp::Or {
            return None;
        }
        let mut exact = true;
        let mut arms = Vec::with_capacity(b.args.len());
        for arm in &b.args {
            let conds = split_conjuncts(arm.clone());
            let m = best_match(env, all, &conds, rt)?;
            exact &= m.used.len() == conds.len();
            arms.push(m);
        }
        Some((pos, arms, exact))
    })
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
            let operand = probe_value(env, k, value)?;
            let cond = OpExpr { op, args: vec![key.clone(), value.clone()] };
            Some(Hit {
                test: ProbeTest::Op { strategy, value: operand },
                cond: BoundExpr::new(ExprKind::Op(Box::new(cond)), q.ty),
                per_element: false,
            })
        }
        ExprKind::ScalarArrayOp(s) if s.use_or && is_key(&s.left) && reads_code_point_order(env, &s.op) => any_probe(env, k, s, rt).map(|test| Hit {
            test,
            cond: q.clone(),
            per_element: k.rule != KeyRule::MinMax,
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
    Some(ProbeTest::AnyOf { strategy, values: s.right.clone() })
}

/// Whether a search of key `k` takes operands of type `ty` as they are.
fn takes_operand(env: &CatalogEnv, k: &Key, ty: Oid) -> bool {
    match k.rule {
        KeyRule::Ordered | KeyRule::Compared => false,
        KeyRule::Hash | KeyRule::HashBy | KeyRule::MinMax => same_encoding(env, ty, k.ty.oid),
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
        KeyRule::Hash | KeyRule::MinMax => coerce_value(env, value, TypeId::of(registry::base_type(env, k.ty.oid))),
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
